//! Removals a seat still owes (PROTO-14): a tree whose removal on `landed` or `closed`
//! failed (a salvage patch that could not be written, a directory that would not go). The
//! end stays recorded in `HGL_ENDED`, so the task's older notes stay moot; the removal is
//! kept here, apart from it, and tried again until it works, then reported.
//!
//! Kept in `<data_dir>/bridge/cleanup/<seat>.json`, so a restarted bridge goes on trying.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hgl_ai_proto::{TaskKey, TreeRecord};
use serde::{Deserialize, Serialize};

/// Largest file read back; a larger one is ignored.
const MAX_FILE: u64 = 16 << 20;

/// Registry deregistration owed after local removal already succeeded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deregister {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<TreeRecord>,
}

/// One removal (or post-removal deregistration) owed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owed {
    pub repo: String,
    pub issue: u64,
    pub review: bool,
    /// Stream sequence of the ending note: a tree made for a later note is not this one's.
    pub end: u64,
    /// Expected branch or review head for a branch-scoped landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    /// Removed tree waiting for registry deregistration (`HGL_TREES`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deregister: Option<Deregister>,
    /// The last error, one line.
    pub error: String,
    /// Tries so far.
    pub tries: u32,
}

impl Owed {
    pub fn task(&self) -> TaskKey {
        TaskKey {
            repo: self.repo.clone(),
            issue: self.issue,
        }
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

    pub fn has_deregister(&self) -> bool {
        self.owed.iter().any(|o| o.deregister.is_some())
    }

    pub fn next_retry_delay(&self, cleanup_retry: Duration, hub_retry: Duration) -> Duration {
        if self.owed.iter().all(|o| o.deregister.is_some()) {
            hub_retry.min(cleanup_retry)
        } else {
            cleanup_retry
        }
    }

    /// Record (or update) a failed removal of `task`'s tree.
    pub fn owe(&mut self, task: &TaskKey, review: bool, end: u64, error: &str) {
        self.owe_scoped(task, review, end, error, None);
    }

    pub fn owe_scoped(
        &mut self,
        task: &TaskKey,
        review: bool,
        end: u64,
        error: &str,
        expected: Option<&str>,
    ) {
        self.record_owed(task, review, end, error, expected, None);
    }

    /// Record (or update) a deferred registry deregistration after local removal succeeded.
    pub fn owe_deregister(
        &mut self,
        task: &TaskKey,
        review: bool,
        end: u64,
        deregister: Deregister,
        error: &str,
    ) {
        self.record_owed(task, review, end, error, None, Some(deregister));
    }

    fn record_owed(
        &mut self,
        task: &TaskKey,
        review: bool,
        end: u64,
        error: &str,
        expected: Option<&str>,
        deregister: Option<Deregister>,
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
            .find(|o| o.task() == *task && o.review == review)
        {
            Some(o) => {
                if deregister.is_some() {
                    o.expected = None;
                } else if end > o.end || (end == o.end && expected.is_some()) {
                    o.expected = expected.map(str::to_owned);
                }
                o.end = o.end.max(end);
                o.deregister = deregister;
                o.error = error;
                o.tries += 1;
            }
            None => self.owed.push(Owed {
                repo: task.repo.clone(),
                issue: task.issue,
                review,
                end,
                expected: expected.map(str::to_owned),
                deregister,
                error,
                tries: 1,
            }),
        }
        self.save_logged();
    }

    /// The removal and deregistration of `task`'s tree are done, or no longer owed.
    pub fn settle(&mut self, task: &TaskKey, review: bool) {
        self.settle_if(task, review, |_| true);
    }

    /// A local tree removal is done or superseded; an owed deregistration of an
    /// already-removed generation remains owed until `tree_del_of` settles it.
    pub fn settle_removal(&mut self, task: &TaskKey, review: bool) {
        self.settle_if(task, review, |o| o.deregister.is_none());
    }

    fn settle_if(&mut self, task: &TaskKey, review: bool, pred: impl Fn(&Owed) -> bool) {
        let before = self.owed.len();
        self.owed
            .retain(|o| !(o.task() == *task && o.review == review && pred(o)));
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
        std::fs::rename(&tmp, path)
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
    fn owed_removals_survive_a_restart() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("cleanup/w1.json");
        let t = TaskKey {
            repo: "demo".into(),
            issue: 7,
        };
        let mut c = Cleanup::load(p.clone());
        c.owe_scoped(
            &t,
            false,
            12,
            "salvage: No space left on device\nmore",
            Some("codex/q7-first"),
        );
        c.owe(&t, false, 12, "again");
        let again = Cleanup::load(p.clone());
        let owed = again.list();
        assert_eq!(owed.len(), 1);
        assert_eq!((owed[0].tries, owed[0].error.as_str()), (2, "again"));
        assert_eq!(owed[0].expected.as_deref(), Some("codex/q7-first"));
        let mut c = again;
        c.settle(&t, false);
        assert!(Cleanup::load(p.clone()).is_empty());

        let dereg = Deregister {
            key: "build-1.w1.demo-7".into(),
            record: None,
        };
        c.owe_deregister(&t, false, 15, dereg.clone(), "registry lock busy");
        c.settle_removal(&t, false);
        let reloaded = Cleanup::load(p.clone());
        assert_eq!(reloaded.list().len(), 1);
        assert_eq!(reloaded.list()[0].deregister, Some(dereg));
        let mut c = reloaded;
        c.settle(&t, false);
        assert!(Cleanup::load(p).is_empty());
    }
}
