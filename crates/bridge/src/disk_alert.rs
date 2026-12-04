//! The controller's low-disk alert (hgl-ai#538, docs/protocol.md PROTO-26), kept in
//! `<data_dir>/bridge/disk-alert.json` so it survives a restart and a failed send: the
//! level last delivered and when, and the alert being delivered, whole. An alert is
//! recorded before it is sent and marked delivered once the hub took it; a restart in
//! between sends the same note again (the same message id: the hub drops the copy). A
//! write of this record that fails is tried again at every beat (rule 12); the alert is
//! sent all the same, as a full disk is when writes fail.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hgl_ai_proto::Note;
use hgl_ai_tree::stale::human_bytes;
use serde::{Deserialize, Serialize};

/// Directories named in an alert.
pub const LARGEST: usize = 8;

/// The level of a low-disk alert; `None` where one is used is ok (clear).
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
    /// The level last delivered (`None`: ok, or none yet).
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
    /// The last write failed: written again at the next beat.
    #[serde(skip)]
    pub dirty: bool,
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

    fn write(&self) -> std::io::Result<()> {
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

    /// Write the state; a failure leaves it `dirty`, to be written again.
    pub fn save(&mut self) {
        match self.write() {
            Ok(()) => self.dirty = false,
            Err(e) => {
                self.dirty = true;
                tracing::warn!("saving the disk alert state: {e}; written again at the next beat");
            }
        }
    }

    /// Whether `level` at Unix time `now` is due an alert (rule 11): a level other than the
    /// one delivered (worse, better or ok), or the same low level again after `every`.
    pub fn due(&self, level: Option<DiskLevel>, now: i64, every: Duration) -> bool {
        if level != self.delivered {
            return true;
        }
        level.is_some() && now - self.delivered_at >= every.as_secs() as i64
    }

    /// The pending alert went: it is the one delivered.
    pub fn delivered(&mut self, now: i64) {
        if let Some(p) = self.pending.take() {
            self.delivered = p.level;
            self.delivered_at = now;
        }
    }
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).display().to_string()
}

fn dirs(p: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(p) else {
        return Vec::new();
    };
    rd.filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// The largest directories two levels below `root` (`<seat>/<task>`, `clones/<repo>`, or
/// whatever else is there), largest first; a first-level directory with nothing below it
/// counts whole. Names are relative to `root`. Blocking: run it off the runtime.
pub fn largest(root: &Path, n: usize) -> Vec<(String, u64)> {
    let mut sizes = Vec::new();
    for top in dirs(root) {
        let below = dirs(&top);
        if below.is_empty() {
            sizes.push((rel(root, &top), hgl_ai_tree::dir_size(&top)));
        }
        for d in below {
            sizes.push((rel(root, &d), hgl_ai_tree::dir_size(&d)));
        }
    }
    sizes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    sizes.truncate(n);
    sizes
}

pub fn render_largest(l: &[(String, u64)]) -> String {
    if l.is_empty() {
        return "none".into();
    }
    l.iter()
        .map(|(name, b)| format!("{name} {}", human_bytes(*b)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Task trees whose real `build` directory exceeds `budget`, largest first. Names are
/// relative to `root`. Blocking: run it off the runtime.
pub fn over_budget(root: &Path, budget: u64, n: usize) -> Vec<(String, u64)> {
    let mut sizes = Vec::new();
    for seat in dirs(root) {
        for tree in dirs(&seat) {
            let build = tree.join(crate::reclaim::BUILD_DIR);
            if !std::fs::symlink_metadata(&build)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            {
                continue;
            }
            let bytes = hgl_ai_tree::dir_size(&build);
            if bytes > budget {
                sizes.push((rel(root, &tree), bytes));
            }
        }
    }
    sizes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    sizes.truncate(n);
    sizes
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::{Kind, Seat};

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn every_level_change_and_each_interval_is_due() {
        assert_eq!(level(500, 200), None);
        assert_eq!(level(399, 200), Some(DiskLevel::Low));
        assert_eq!(level(199, 200), Some(DiskLevel::Critical));
        let mut s = AlertState::default();
        assert!(!s.due(None, 0, HOUR), "ok, nothing told: nothing");
        assert!(s.due(Some(DiskLevel::Low), 0, HOUR));
        s.delivered = Some(DiskLevel::Low);
        s.delivered_at = 100;
        assert!(!s.due(Some(DiskLevel::Low), 3699, HOUR));
        assert!(
            s.due(Some(DiskLevel::Low), 3700, HOUR),
            "again after the interval"
        );
        assert!(s.due(Some(DiskLevel::Critical), 101, HOUR), "worse");
        s.delivered = Some(DiskLevel::Critical);
        assert!(!s.due(Some(DiskLevel::Critical), 3699, HOUR));
        assert!(s.due(Some(DiskLevel::Critical), 3700, HOUR));
        assert!(
            s.due(Some(DiskLevel::Low), 101, HOUR),
            "better is a change too"
        );
        assert!(s.due(None, 101, HOUR), "ok after an alert");
    }

    #[test]
    fn the_state_survives_a_restart_and_a_failed_write_stays_dirty() {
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
        s.save();
        assert!(!s.dirty);
        let mut back = AlertState::load(p.clone());
        assert_eq!(back.pending.as_ref().unwrap().note.msg_id(), note.msg_id());
        // The file's place taken by a directory: the write fails, and is kept to do.
        std::fs::remove_file(&p).unwrap();
        std::fs::create_dir_all(p.join("blocker")).unwrap();
        back.delivered(42);
        back.save();
        assert!(back.dirty);
        std::fs::remove_dir_all(&p).unwrap();
        back.save();
        assert!(!back.dirty);
        let again = AlertState::load(p);
        assert_eq!(
            (again.delivered, again.delivered_at),
            (Some(DiskLevel::Critical), 42)
        );
        assert!(again.pending.is_none());
    }

    #[test]
    fn largest_names_second_level_dirs() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::create_dir_all(r.join("w1/demo-1/src")).unwrap();
        std::fs::write(r.join("w1/demo-1/src/f"), vec![0u8; 3000]).unwrap();
        std::fs::create_dir_all(r.join("w1/demo-2")).unwrap();
        std::fs::write(r.join("w1/demo-2/f"), vec![0u8; 1000]).unwrap();
        std::fs::create_dir_all(r.join("calibration")).unwrap();
        std::fs::write(r.join("calibration/f"), vec![0u8; 5000]).unwrap();
        let l = largest(r, 2);
        assert_eq!(
            l.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["calibration", "w1/demo-1"]
        );
        assert!(render_largest(&l).starts_with("calibration 5 kB, w1/demo-1"));
    }

    #[test]
    fn budget_pressure_measures_only_task_build_output() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        for (tree, dir, bytes) in [
            ("w1/demo-1", "src", 9000),
            ("w1/demo-1", "build", 3000),
            ("w1/demo-2", "build", 1000),
            ("w2/demo-3", "build", 4000),
        ] {
            let dir = r.join(tree).join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("f"), vec![0u8; bytes]).unwrap();
        }
        std::fs::create_dir_all(r.join("w1/demo-4")).unwrap();
        std::os::unix::fs::symlink(r.join("w2/demo-3/build"), r.join("w1/demo-4/build")).unwrap();
        assert_eq!(
            over_budget(r, 1500, 2),
            [("w2/demo-3".into(), 4000), ("w1/demo-1".into(), 3000)]
        );
        assert_eq!(over_budget(r, 0, 8).len(), 3);
    }
}
