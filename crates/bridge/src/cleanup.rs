//! Removals a seat still owes (PROTO-14): a tree whose removal on `landed` or `closed`
//! failed (a salvage patch that could not be written, a directory that would not go). The
//! end stays recorded in `HGL_ENDED`, so the task's older notes stay moot; the removal is
//! kept here, apart from it, and tried again. Invalid repository names are kept only
//! until their discard report is published.
//!
//! Kept in `<data_dir>/bridge/cleanup/<seat>.json`, so a restarted bridge goes on trying.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use hgl_ai_bus::power::DisplacedTree;
use hgl_ai_proto::{TaskKey, check_task_repo};
use serde::{Deserialize, Serialize};

/// Largest file read back; a larger one is ignored.
const MAX_FILE: u64 = 16 << 20;

/// One removal owed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owed {
    pub repo: String,
    pub issue: u64,
    pub review: bool,
    /// Stream sequence of the ending note: a tree made for a later note is not this one's.
    pub end: u64,
    /// Original delivery generation, including across restart and retry.
    #[serde(default)]
    pub end_stream: i128,
    /// Expected branch or review head for a branch-scoped landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    /// A cumulative review owns cleanup of this exact generation, including
    /// deregistration after the local task file has gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<DisplacedTree>,
    /// The last error, one line.
    pub error: String,
    /// Tries so far.
    pub tries: u32,
}

impl Owed {
    pub fn stamp(&self) -> hgl_ai_bus::DeliveryStamp {
        hgl_ai_bus::DeliveryStamp {
            stream_created: self.end_stream,
            seq: self.end,
        }
    }

    pub fn task(&self) -> TaskKey {
        TaskKey {
            repo: self.repo.clone(),
            issue: self.issue,
        }
    }

    pub fn is_invalid_removal(&self) -> bool {
        self.audit.is_none() && check_task_repo(&self.repo).is_err()
    }
}

#[derive(Debug, Default)]
pub struct Cleanup {
    path: Option<PathBuf>,
    owed: Vec<Owed>,
}

impl Cleanup {
    /// The removals recorded at `path`; none when the file is missing or unreadable (logged).
    pub fn load(path: PathBuf) -> Cleanup {
        let owed = match read(&path) {
            Ok(o) => o,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                tracing::warn!(path = %path.display(), "ignoring the removals owed: {e}");
                Vec::new()
            }
        };
        Cleanup {
            path: Some(path),
            owed,
        }
    }

    pub fn list(&self) -> Vec<Owed> {
        self.owed.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.owed.is_empty()
    }

    /// Invalid removals owe only a report. Both tree types for an ending note share one.
    pub fn invalid_reports(&self) -> BTreeSet<(TaskKey, u64)> {
        self.owed
            .iter()
            .filter(|o| o.is_invalid_removal())
            .map(|o| (o.task(), o.end))
            .collect()
    }

    pub fn settle_invalid_report(&mut self, task: &TaskKey, end: u64) {
        self.owed
            .retain(|o| !(o.is_invalid_removal() && o.end == end && o.task() == *task));
        self.save_logged();
    }

    pub fn audit(&self, task: &TaskKey, seq: u64) -> Option<DisplacedTree> {
        self.owed
            .iter()
            .find(|o| o.end == seq && o.task() == *task && o.audit.is_some())
            .and_then(|o| o.audit.clone())
    }

    /// Retain failed writes in memory too. Redelivery must retry the write
    /// before removing the only local copy of the generation.
    pub fn begin_audit(&mut self, tree: &DisplacedTree, end: u64) -> std::io::Result<()> {
        if let Some(o) = self
            .owed
            .iter_mut()
            .find(|o| o.audit.as_ref() == Some(tree))
        {
            o.end = o.end.max(end);
            return self.save();
        }
        self.owed.push(Owed {
            repo: tree.task.repo.clone(),
            issue: tree.task.issue,
            review: true,
            end,
            end_stream: 0,
            expected: None,
            audit: Some(tree.clone()),
            error: String::new(),
            tries: 0,
        });
        self.save()
    }

    pub fn settle_audit(&mut self, tree: &DisplacedTree) {
        self.owed.retain(|o| o.audit.as_ref() != Some(tree));
        self.save_logged();
    }

    /// Record (or update) a failed removal of `task`'s tree.
    pub fn owe(
        &mut self,
        task: &TaskKey,
        review: bool,
        end: hgl_ai_bus::DeliveryStamp,
        error: &str,
    ) {
        self.owe_scoped(task, review, end, error, None);
    }

    pub fn owe_scoped(
        &mut self,
        task: &TaskKey,
        review: bool,
        end: hgl_ai_bus::DeliveryStamp,
        error: &str,
        expected: Option<&str>,
    ) {
        let error: String = error
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(300)
            .collect();
        match self
            .owed
            .iter_mut()
            .find(|o| o.audit.is_none() && o.task() == *task && o.review == review)
        {
            Some(o) => {
                if end > o.stamp() || (end == o.stamp() && expected.is_some()) {
                    o.expected = expected.map(str::to_owned);
                    o.end_stream = end.stream_created;
                    o.end = end.seq;
                }
                o.error = error;
                o.tries += 1;
            }
            None => self.owed.push(Owed {
                repo: task.repo.clone(),
                issue: task.issue,
                review,
                end: end.seq,
                end_stream: end.stream_created,
                expected: expected.map(str::to_owned),
                audit: None,
                error,
                tries: 1,
            }),
        }
        self.save_logged();
    }

    /// The removal of `task`'s tree is done, or no longer owed.
    pub fn settle(&mut self, task: &TaskKey, review: bool) {
        let before = self.owed.len();
        self.owed
            .retain(|o| o.audit.is_some() || o.task() != *task || o.review != review);
        if self.owed.len() != before {
            self.save_logged();
        }
    }

    fn save_logged(&self) {
        if let Err(e) = self.save() {
            tracing::warn!("saving the removals owed: {e}");
        }
    }

    fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let tmp = path.with_extension("json.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(&self.owed)?)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(dir)?.sync_all()
    }
}

fn read(path: &Path) -> std::io::Result<Vec<Owed>> {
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
    fn settling_an_invalid_report_keeps_the_audit_journal() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("cleanup/r1.json");
        let task = TaskKey {
            repo: "owner/demo".into(),
            issue: hgl_ai_proto::WIDE_REVIEW_BIT | 7,
        };
        let tree = DisplacedTree {
            seat: hgl_ai_proto::Seat::new("r1").unwrap(),
            task: task.clone(),
            review: true,
            created_at: "20261215T000000Z".into(),
            seq: Some(11),
            handoff_seq: None,
        };
        let mut cleanup = Cleanup::load(path.clone());
        cleanup.begin_audit(&tree, 12).unwrap();
        assert!(cleanup.invalid_reports().is_empty());
        cleanup.owe(
            &task,
            true,
            hgl_ai_bus::DeliveryStamp {
                stream_created: 0,
                seq: 12,
            },
            "invalid repo",
        );
        assert_eq!(cleanup.invalid_reports(), [(task.clone(), 12)].into());
        cleanup.settle_invalid_report(&task, 12);

        let saved = Cleanup::load(path);
        assert!(saved.invalid_reports().is_empty());
        assert_eq!(saved.audit(&task, 12), Some(tree));
    }

    #[test]
    fn owed_removals_survive_a_restart() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("cleanup/w1.json");
        let t = TaskKey {
            repo: "demo".into(),
            issue: 7,
        };
        let mut c = Cleanup::load(p.clone());
        let stamp = hgl_ai_bus::DeliveryStamp {
            stream_created: 20,
            seq: 12,
        };
        c.owe_scoped(
            &t,
            false,
            stamp,
            "salvage: No space left on device\nmore",
            Some("codex/q7-first"),
        );
        c.owe(
            &t,
            false,
            hgl_ai_bus::DeliveryStamp {
                stream_created: 10,
                seq: 35,
            },
            "again",
        );
        let again = Cleanup::load(p.clone());
        let owed = again.list();
        assert_eq!(owed.len(), 1);
        assert_eq!(owed[0].stamp(), stamp);
        assert_eq!((owed[0].tries, owed[0].error.as_str()), (2, "again"));
        assert_eq!(owed[0].expected.as_deref(), Some("codex/q7-first"));
        let mut c = again;
        c.settle(&t, false);
        assert!(Cleanup::load(p).is_empty());
    }
}
