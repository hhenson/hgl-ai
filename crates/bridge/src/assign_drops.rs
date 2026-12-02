//! Duplicate or stale `assign` notes already reported to their sender (hgl-ai#467).
//!
//! Kept in `<data_dir>/bridge/assign-drops/<seat>.json` for [`KEEP`], longer than the
//! stream keeps notes (PROTO-2), so a redelivered duplicate assignment is reported once
//! across bridge restarts.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How long a reported drop is kept: the stream's `max_age` and a day.
pub const KEEP: Duration = Duration::from_secs(hgl_ai_bus::NOTES_MAX_AGE.as_secs() + 86_400);
/// Most entries kept; the oldest go first.
const MAX_ENTRIES: usize = 10_000;
/// Largest file read back; a larger one is ignored.
const MAX_FILE: u64 = 16 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    seq: u64,
    /// Unix seconds when the drop was reported.
    at: i64,
}

#[derive(Debug, Default)]
pub struct AssignDrops {
    path: Option<PathBuf>,
    map: BTreeMap<u64, i64>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl AssignDrops {
    /// The reported drops at `path`; none when missing or unreadable (logged).
    pub fn load(path: PathBuf) -> AssignDrops {
        let mut drops = AssignDrops {
            path: Some(path),
            map: BTreeMap::new(),
        };
        let path = drops.path.as_deref().expect("set");
        match read(path) {
            Ok(entries) => {
                for e in entries {
                    drops.map.insert(e.seq, e.at);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(path = %path.display(), "ignoring the assign drop log: {e}")
            }
        }
        drops.prune(now());
        drops
    }

    /// Whether the dropped `assign` at `seq` has already been reported to its sender.
    pub fn contains(&self, seq: u64) -> bool {
        self.map.contains_key(&seq)
    }

    /// Record that the dropped `assign` at `seq` has been reported to its sender, and save.
    pub fn record(&mut self, seq: u64) {
        let now = now();
        self.map.insert(seq, now);
        self.prune(now);
        if let Err(e) = self.save() {
            tracing::warn!("saving the assign drop log: {e}");
        }
    }

    fn prune(&mut self, now: i64) {
        let keep = KEEP.as_secs() as i64;
        self.map.retain(|_, at| now - *at <= keep);
        while self.map.len() > MAX_ENTRIES {
            let oldest = self
                .map
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(seq, _)| *seq)
                .expect("not empty");
            self.map.remove(&oldest);
        }
    }

    fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let entries: Vec<Entry> = self
            .map
            .iter()
            .map(|(seq, at)| Entry { seq: *seq, at: *at })
            .collect();
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let tmp = path.with_extension("json.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(&entries)?)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    }
}

fn read(path: &Path) -> std::io::Result<Vec<Entry>> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_FILE + 1)
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_FILE {
        return Err(std::io::Error::other("over the size limit"));
    }
    serde_json::from_slice(&buf).map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_persist_and_expire() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("assign-drops/w1.json");
        let mut drops = AssignDrops::load(p.clone());
        assert!(!drops.contains(7));
        drops.record(7);
        drops.record(9);
        assert!(drops.contains(7) && drops.contains(9));
        let back = AssignDrops::load(p.clone());
        assert!(back.contains(7) && back.contains(9));
        let old = now() - KEEP.as_secs() as i64 - 1;
        let text = format!(
            "[{{\"seq\":3,\"at\":{old}}},{{\"seq\":7,\"at\":{}}}]",
            now()
        );
        std::fs::write(&p, text).unwrap();
        let reloaded = AssignDrops::load(p.clone());
        assert!(!reloaded.contains(3), "expired");
        assert!(reloaded.contains(7));
        std::fs::write(&p, "not json").unwrap();
        assert!(!AssignDrops::load(p).contains(7));
    }
}
