//! The controller's low-disk alert (hgl-ai#538, docs/protocol.md PROTO-26), kept in
//! `<data_dir>/bridge/disk-alert.json` so it survives a restart and a failed send (review
//! 6122762587): the level last delivered and when, and the alert being delivered, whole.
//! An alert is recorded before it is sent and cleared once the hub took it; a restart in
//! between sends the same note again (the same message id: the hub drops the copy).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hgl_ai_proto::Note;
use serde::{Deserialize, Serialize};

/// The level of a low-disk alert; `None` where one is used is clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskLevel {
    Low,
    Critical,
}

/// The level free space `free` GB is at, against `min` GB.
pub fn level(free: u64, min: u64) -> Option<DiskLevel> {
    if free < min {
        Some(DiskLevel::Critical)
    } else if free < min.saturating_mul(2) {
        Some(DiskLevel::Low)
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub level: Option<DiskLevel>,
    pub note: Note,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AlertState {
    /// The level last delivered (`None`: clear, or none yet).
    #[serde(default)]
    pub delivered: Option<DiskLevel>,
    /// When it was delivered, Unix seconds.
    #[serde(default)]
    pub delivered_at: i64,
    /// The alert recorded and not yet taken by the hub.
    #[serde(default)]
    pub pending: Option<Pending>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl AlertState {
    /// The state at `path`; empty when missing or unreadable (logged).
    pub fn load(path: PathBuf) -> AlertState {
        let mut s = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice::<AlertState>(&b).unwrap_or_else(|e| {
                tracing::warn!(path = %path.display(), "ignoring the disk alert state: {e}");
                AlertState::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => AlertState::default(),
            Err(e) => {
                tracing::warn!(path = %path.display(), "ignoring the disk alert state: {e}");
                AlertState::default()
            }
        };
        s.path = Some(path);
        s
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let tmp = path.with_extension("json.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(self).expect("encodes"))?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    }

    /// Whether `level` at Unix time `now` is due an alert: a worse level than the one
    /// delivered, critical again after `every`, or clear after a delivered alert.
    pub fn due(&self, level: Option<DiskLevel>, now: i64, every: Duration) -> bool {
        match (level, self.delivered) {
            (None, prev) => prev.is_some(),
            (Some(DiskLevel::Critical), Some(DiskLevel::Critical)) => {
                now - self.delivered_at >= every.as_secs() as i64
            }
            (Some(l), Some(p)) => l > p,
            (Some(_), None) => true,
        }
    }

    /// The pending alert went: it is the one delivered.
    pub fn delivered(&mut self, now: i64) {
        if let Some(p) = self.pending.take() {
            self.delivered = p.level;
            self.delivered_at = now;
        }
    }

    /// A lower level that is not due (critical eased to low) is remembered, so a later
    /// critical is due again.
    pub fn eased(&mut self, level: Option<DiskLevel>) {
        if let (Some(l), Some(p)) = (level, self.delivered)
            && l < p
        {
            self.delivered = Some(l);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::{Kind, Seat};

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn levels_and_due() {
        assert_eq!(level(500, 200), None);
        assert_eq!(level(399, 200), Some(DiskLevel::Low));
        assert_eq!(level(199, 200), Some(DiskLevel::Critical));
        let mut s = AlertState::default();
        assert!(!s.due(None, 0, HOUR), "nothing to clear");
        assert!(s.due(Some(DiskLevel::Low), 0, HOUR));
        s.delivered = Some(DiskLevel::Low);
        assert!(!s.due(Some(DiskLevel::Low), 10, HOUR));
        assert!(s.due(Some(DiskLevel::Critical), 10, HOUR));
        s.delivered = Some(DiskLevel::Critical);
        s.delivered_at = 100;
        assert!(!s.due(Some(DiskLevel::Critical), 3699, HOUR));
        assert!(s.due(Some(DiskLevel::Critical), 3700, HOUR));
        s.eased(Some(DiskLevel::Low));
        assert_eq!(s.delivered, Some(DiskLevel::Low));
        assert!(s.due(Some(DiskLevel::Critical), 101, HOUR));
        assert!(s.due(None, 101, HOUR));
    }

    #[test]
    fn the_state_survives_a_restart() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("bridge/disk-alert.json");
        let mut s = AlertState::load(p.clone());
        let note = Note::new(
            Seat::new("h").unwrap(),
            Seat::new("controller").unwrap(),
            Kind::Note,
            "x",
        );
        s.pending = Some(Pending {
            level: Some(DiskLevel::Critical),
            note: note.clone(),
        });
        s.save().unwrap();
        let back = AlertState::load(p.clone());
        assert_eq!(back.pending.as_ref().unwrap().note.msg_id(), note.msg_id());
        let mut back = back;
        back.delivered(42);
        back.save().unwrap();
        let again = AlertState::load(p);
        assert_eq!(
            (again.delivered, again.delivered_at),
            (Some(DiskLevel::Critical), 42)
        );
        assert!(again.pending.is_none());
    }
}
