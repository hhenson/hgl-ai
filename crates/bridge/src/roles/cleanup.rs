//! Removals a seat still owes (PROTO-14): a tree whose removal on `landed` or `closed`
//! failed (a salvage patch that could not be written, a directory that would not go). The
//! end stays recorded in `HGL_ENDED`, so the task's older notes stay moot; the removal is
//! kept here, apart from it, and tried again until it works, then reported.
//!
//! Kept in `<data_dir>/bridge/cleanup/<seat>.json`, so a restarted bridge goes on trying.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use hgl_ai_proto::{Seat, TaskKey};
use hgl_ai_tree::IsClosed;
use hgl_ai_tree::clean::Clean;
use hgl_ai_tree::stale::human_bytes;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::lock::FileLock;
use crate::{Bridge, BusApi, lock};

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
    /// Expected branch or review head for a branch-scoped landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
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
                if end > o.end || (end == o.end && expected.is_some()) {
                    o.expected = expected.map(str::to_owned);
                }
                o.end = o.end.max(end);
                o.error = error;
                o.tries += 1;
            }
            None => self.owed.push(Owed {
                repo: task.repo.clone(),
                issue: task.issue,
                review,
                end,
                expected: expected.map(str::to_owned),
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
            .retain(|o| !(o.task() == *task && o.review == review));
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

/// Look up closed work only while the report is still running.
pub(crate) fn issue_closed(
    closed: &dyn IsClosed,
    stopped: Option<&watch::Receiver<bool>>,
    repo: &str,
    issue: u64,
    pr: bool,
) -> Option<bool> {
    if stopped.is_some_and(|stop| *stop.borrow()) {
        return None;
    }
    closed.is_closed(repo, issue, pr)
}

impl<B: BusApi> Bridge<B> {
    /// The clean-only removal (hgl-ai#538, PROTO-25): each listed tree of a seat this bridge
    /// serves, judged and removed under its turn lock, taken as it is
    /// ([`FileLock::existing_turn`]) and held by the blocking jobs themselves until the
    /// directory is gone; [`hgl_ai_tree::Trees::remove_if_clean`] decides. A directory whose
    /// clean removal stopped (its record in place of `task.json`) is resumed through the same
    /// gates ([`hgl_ai_tree::Trees::resume_clean`]). Only once the checkout is gone is the
    /// tree deregistered, and only while the registry holds its record; then the directory
    /// goes ([`hgl_ai_tree::Trees::finish_removal`]). Any lock or read failure keeps it.
    pub(crate) async fn remove_clean(&self, list: &[hgl_ai_tree::LocalTree], body: &mut String) {
        let served: Vec<Seat> = lock(&self.served).keys().cloned().collect();
        let (mut removed, mut kept) = (Vec::new(), Vec::new());
        for t in list.iter().filter(|t| served.contains(&t.record.seat)) {
            let key = t.record.key();
            let stopped = t.file.is_none();
            if stopped
                && std::fs::symlink_metadata(t.dir.join(hgl_ai_tree::clean::CLEANING_FILE)).is_err()
            {
                continue;
            }
            let guard = match FileLock::existing_turn(&t.dir.join(crate::lock::TURN_LOCK)) {
                Ok(Some(g)) => g,
                Ok(None) => continue,
                Err(e) => {
                    kept.push(format!("- {key}: turn lock: {e}"));
                    continue;
                }
            };
            let (trees, pr, dir, listed) = (
                self.trees.clone(),
                self.deps.pr.clone(),
                t.dir.clone(),
                t.file.clone(),
            );
            // The guard moves into the job: a cancelled report cannot release it while the
            // removal runs.
            let res = tokio::task::spawn_blocking(move || {
                let r = match &listed {
                    Some(l) => trees.remove_if_clean(&dir, l, pr.as_ref()),
                    None => trees.resume_clean(&dir, pr.as_ref()),
                };
                (guard, r)
            })
            .await;
            let (guard, rm, record) = match res {
                Ok((g, Ok(Clean::Removed(rm, record)))) => (g, rm, record),
                Ok((_, Ok(Clean::Kept(why)))) => {
                    kept.push(format!("- {key}: {why}"));
                    continue;
                }
                Ok((_, Err(e))) => {
                    kept.push(format!("- {key}: {e}"));
                    continue;
                }
                Err(e) => {
                    kept.push(format!("- {key}: {e}"));
                    continue;
                }
            };
            // The record removed is this directory's own (its key the listed one).
            let rec = self.trees.record(&t.dir, &record, 0);
            if rec.key() != key {
                kept.push(format!("- {key}: removed; its record names {}", rec.key()));
                continue;
            }
            // Deregistered only while the registry holds this tree's record: a tree made
            // anew at the key keeps its own. A failure leaves the record and the directory
            // for the next pass.
            let _reg = self.registry_lock(&key).await;
            let _file_lock =
                match crate::lock::FileLock::registry(self.trees.layout().root(), &key).await {
                    Ok(held) => held,
                    Err(e) => {
                        kept.push(format!("- {key}: removed; locking its registry entry: {e}"));
                        continue;
                    }
                };
            if let Err(e) = self.bus.tree_del_of(&rec).await {
                kept.push(format!("- {key}: removed; still registered: {e}"));
                continue;
            }
            let (trees, dir) = (self.trees.clone(), t.dir.clone());
            let res = tokio::task::spawn_blocking(move || {
                let r = trees.finish_removal(&dir, &record);
                drop(guard);
                r
            })
            .await;
            match res {
                Ok(Ok(None)) => removed.push(format!("- {key} ({})", human_bytes(rm.freed_bytes))),
                Ok(Ok(Some(why))) => kept.push(format!("- {key}: removed; {why}")),
                Ok(Err(e)) => kept.push(format!("- {key}: finishing the removal: {e}")),
                Err(e) => kept.push(format!("- {key}: finishing the removal: {e}")),
            }
        }
        if !removed.is_empty() {
            let _ = writeln!(body, "Removed, merged and clean:\n{}", removed.join("\n"));
        }
        if !kept.is_empty() {
            let _ = writeln!(body, "Kept:\n{}", kept.join("\n"));
        }
    }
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
        assert!(Cleanup::load(p).is_empty());
    }
}
