//! This host's record of a seat's turn activity (hgl-ai#1467), advertised in the heartbeat
//! as [`SeatActivity`] for the fleet health check. Kept in
//! `<data_dir>/bridge/activity/<seat>.json` so a bridge restart keeps the last turn's end.
//!
//! The record claims that no turn of the seat ended unseen since `observed_since`. The
//! bridge refreshes `seen_at` while it serves the seat; a record last seen longer ago than
//! [`GAP`] may have missed turns served elsewhere, so it starts again with no last turn.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_kit::clock::{parse_stamp, utc_stamp};
use serde::{Deserialize, Serialize};

/// Longest unobserved interval a restart may bridge: beyond the host record's expiry
/// (`HOSTS_TTL`, 2 minutes), another bridge could have taken the seat's lease. A bridge
/// that relies on its own lease goes by this. How long one waits for another's lease is
/// its setting `seat_lease_s`, which is never under this, so hosts may differ in it.
pub const GAP: TimeDelta = TimeDelta::minutes(2);
/// How often serving refreshes `seen_at` on disk; well inside [`GAP`].
const REFRESH: TimeDelta = TimeDelta::seconds(30);
/// Largest file read back; a larger one is ignored.
const MAX_FILE: u64 = 4 << 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    observed_since: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_turn_ended_at: Option<String>,
    seen_at: String,
}

#[derive(Debug, Default)]
pub struct Activity {
    path: Option<PathBuf>,
    record: Option<Record>,
}

impl Activity {
    /// The record at `path` when it was seen within [`GAP`] of `now`; otherwise a new
    /// observation from `now`. Saved at once, so a restart finds it.
    pub fn load(path: PathBuf, now: DateTime<Utc>) -> Activity {
        let held = match read(&path) {
            Ok(record) => Some(record),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                tracing::warn!(path = %path.display(), "ignoring the seat activity: {e}");
                None
            }
        };
        let continuous = held.filter(|r| {
            let seen = parse_stamp(&r.seen_at);
            parse_stamp(&r.observed_since).is_some_and(|since| Some(since) <= seen)
                && r.last_turn_ended_at
                    .as_deref()
                    .is_none_or(|end| parse_stamp(end).is_some_and(|end| Some(end) <= seen))
                && seen.is_some_and(|seen| seen <= now && now - seen <= GAP)
        });
        let record = continuous.unwrap_or_else(|| Record {
            observed_since: utc_stamp(now),
            last_turn_ended_at: None,
            seen_at: utc_stamp(now),
        });
        let mut activity = Activity {
            path: Some(path),
            record: Some(record),
        };
        activity.seen(now, true);
        activity
    }

    /// What the heartbeat advertises; none before the seat's state is loaded.
    pub fn advertise(&self) -> Option<SeatActivity> {
        self.record.as_ref().map(|r| SeatActivity {
            observed_since: r.observed_since.clone(),
            last_turn_ended_at: r.last_turn_ended_at.clone(),
        })
    }

    /// A turn of the seat ended at `now`.
    pub fn turn_ended(&mut self, now: DateTime<Utc>) {
        if let Some(r) = &mut self.record {
            r.last_turn_ended_at = Some(utc_stamp(now));
        }
        self.seen(now, true);
    }

    /// The seat is still served at `now`; written when the copy on disk is old.
    pub fn serving(&mut self, now: DateTime<Utc>) {
        self.seen(now, false);
    }

    fn seen(&mut self, now: DateTime<Utc>, force: bool) {
        let Some(r) = &mut self.record else { return };
        let stale = parse_stamp(&r.seen_at).is_none_or(|seen| now - seen >= REFRESH);
        if !force && !stale {
            return;
        }
        r.seen_at = utc_stamp(now);
        if let Some(path) = &self.path
            && let Err(e) = save(path, r)
        {
            tracing::warn!(path = %path.display(), "saving the seat activity: {e}");
        }
    }
}

fn read(path: &Path) -> std::io::Result<Record> {
    let mut buf = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_FILE + 1)
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_FILE {
        return Err(std::io::Error::other("file too large"));
    }
    serde_json::from_slice(&buf).map_err(std::io::Error::other)
}

fn save(path: &Path, record: &Record) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec(record)?)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        parse_stamp(s).unwrap()
    }

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn a_first_load_observes_from_now_with_no_turn() {
        let d = dir();
        let a = Activity::load(d.path().join("w1.json"), at("20261209T100000Z"));
        assert_eq!(
            a.advertise(),
            Some(SeatActivity {
                observed_since: "20261209T100000Z".into(),
                last_turn_ended_at: None,
            })
        );
    }

    #[test]
    fn a_turn_end_survives_a_restart_within_the_gap() {
        let d = dir();
        let path = d.path().join("w1.json");
        let mut a = Activity::load(path.clone(), at("20261209T100000Z"));
        a.turn_ended(at("20261209T101500Z"));
        a.serving(at("20261209T103000Z"));
        // Restarted two minutes after the last refresh: still continuous.
        let b = Activity::load(path, at("20261209T103200Z"));
        assert_eq!(
            b.advertise(),
            Some(SeatActivity {
                observed_since: "20261209T100000Z".into(),
                last_turn_ended_at: Some("20261209T101500Z".into()),
            })
        );
    }

    #[test]
    fn a_gap_longer_than_the_lease_starts_a_new_observation() {
        let d = dir();
        let path = d.path().join("w1.json");
        let mut a = Activity::load(path.clone(), at("20261209T100000Z"));
        a.turn_ended(at("20261209T101500Z"));
        let b = Activity::load(path, at("20261209T101701Z"));
        assert_eq!(
            b.advertise(),
            Some(SeatActivity {
                observed_since: "20261209T101701Z".into(),
                last_turn_ended_at: None,
            })
        );
    }

    #[test]
    fn serving_refreshes_the_file_only_when_it_is_old() {
        let d = dir();
        let path = d.path().join("w1.json");
        let mut a = Activity::load(path.clone(), at("20261209T100000Z"));
        a.serving(at("20261209T100010Z"));
        assert_eq!(read(&path).unwrap().seen_at, "20261209T100000Z");
        a.serving(at("20261209T100030Z"));
        assert_eq!(read(&path).unwrap().seen_at, "20261209T100030Z");
    }

    #[test]
    fn an_unreadable_or_inconsistent_file_starts_a_new_observation() {
        let d = dir();
        let path = d.path().join("w1.json");
        std::fs::write(&path, b"not json").unwrap();
        let a = Activity::load(path.clone(), at("20261209T100000Z"));
        assert_eq!(a.advertise().unwrap().observed_since, "20261209T100000Z");
        // A last turn after the record's own refresh is not evidence it observed.
        std::fs::write(
            &path,
            br#"{"observed_since":"20261209T090000Z","last_turn_ended_at":"20261209T100100Z","seen_at":"20261209T100000Z"}"#,
        )
        .unwrap();
        let b = Activity::load(path.clone(), at("20261209T100100Z"));
        assert_eq!(
            b.advertise(),
            Some(SeatActivity {
                observed_since: "20261209T100100Z".into(),
                last_turn_ended_at: None,
            })
        );
        // A refresh in the future is not continuity either.
        std::fs::write(
            &path,
            br#"{"observed_since":"20261209T090000Z","seen_at":"20261209T110000Z"}"#,
        )
        .unwrap();
        let c = Activity::load(path, at("20261209T100100Z"));
        assert_eq!(c.advertise().unwrap().observed_since, "20261209T100100Z");
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatActivity {
    /// Since when this host has observed every turn of the seat without a gap.
    pub observed_since: String,
    /// When the seat's last turn ended; absent when none has ended since `observed_since`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_ended_at: Option<String>,
}
