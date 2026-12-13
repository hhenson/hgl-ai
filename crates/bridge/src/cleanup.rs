//! Removals a seat still owes (PROTO-14): a tree whose removal on `landed` or `closed`
//! failed (a salvage patch that could not be written, a directory that would not go). The
//! end stays recorded in `HGL_ENDED`, so the task's older notes stay moot; the removal is
//! kept here, apart from it, and tried again until it works, then reported.
//!
//! Kept in `<data_dir>/bridge/cleanup/<seat>.json`, so a restarted bridge goes on trying.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use hgl_ai_proto::{TaskKey, TreeRecord};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Largest file read back; a larger one is ignored.
const MAX_FILE: u64 = 16 << 20;

fn cap_error(error: &str) -> String {
    error
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(300)
        .collect()
}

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
        Cleanup {
            owed: load_json(&path, "the removals owed"),
            path: Some(path),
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
        if let Err(e) = self.try_owe_scoped(task, review, end, error, expected) {
            tracing::warn!("saving the removals owed: {e}");
        }
    }

    /// Record (or update) a failed removal of `task`'s tree and return any journal write error.
    pub fn try_owe_scoped(
        &mut self,
        task: &TaskKey,
        review: bool,
        end: u64,
        error: &str,
        expected: Option<&str>,
    ) -> std::io::Result<()> {
        let error = cap_error(error);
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
        match self.path.as_deref() {
            Some(path) => save_json(path, &self.owed),
            None => Ok(()),
        }
    }

    /// The removal of `task`'s tree is done, or no longer owed.
    pub fn settle(&mut self, task: &TaskKey, review: bool) {
        let before = self.owed.len();
        self.owed
            .retain(|o| !(o.task() == *task && o.review == review));
        if self.owed.len() != before {
            save_logged(self.path.as_deref(), &self.owed, "the removals owed");
        }
    }
}

/// Registry deregistration owed for one removed tree generation (`HGL_TREES`), kept
/// independently of local removals so a newer generation never overwrites an older debt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeregisterOwed {
    pub repo: String,
    pub issue: u64,
    pub review: bool,
    pub end: u64,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<TreeRecord>,
    /// True once local removal finished and deregistration was deferred (busy mutex or bus error).
    #[serde(default)]
    pub deferred: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub tries: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeregisterKey {
    pub key: String,
    pub generation: Option<(String, Option<u64>)>,
    pub fallback_end: Option<u64>,
}

impl DeregisterOwed {
    pub fn task(&self) -> TaskKey {
        TaskKey {
            repo: self.repo.clone(),
            issue: self.issue,
        }
    }

    pub fn generation_key(&self) -> DeregisterKey {
        match &self.record {
            Some(r) => DeregisterKey {
                key: self.key.clone(),
                generation: Some((r.created_at.clone(), r.seq)),
                fallback_end: None,
            },
            None => DeregisterKey {
                key: self.key.clone(),
                generation: None,
                fallback_end: Some(self.end),
            },
        }
    }

    pub fn same_generation(&self, other: &Self) -> bool {
        self.generation_key() == other.generation_key()
    }
}

/// Durable queue of post-removal registry deregistrations, stored in
/// `<data_dir>/bridge/cleanup/<seat>.deregister.json`.
#[derive(Debug, Default)]
pub struct DeregisterQueue {
    path: Option<PathBuf>,
    owed: Vec<DeregisterOwed>,
}

impl DeregisterQueue {
    pub fn load(path: PathBuf) -> Self {
        DeregisterQueue {
            owed: load_json(&path, "the deregistrations owed"),
            path: Some(path),
        }
    }

    pub fn list(&self) -> Vec<DeregisterOwed> {
        self.owed.clone()
    }

    /// Persist a tree generation's deregistration intent before local deletion begins.
    /// Returns `Ok(true)` if newly staged, `Ok(false)` if already present, or `Err` if
    /// writing the journal failed (leaving in-memory state unchanged).
    pub fn stage(
        &mut self,
        task: &TaskKey,
        review: bool,
        end: u64,
        key: String,
        record: Option<TreeRecord>,
    ) -> std::io::Result<bool> {
        let entry = DeregisterOwed {
            repo: task.repo.clone(),
            issue: task.issue,
            review,
            end,
            key,
            record,
            deferred: false,
            error: None,
            tries: 0,
        };
        if self.owed.iter().any(|o| {
            o.same_generation(&entry)
                || (entry.record.is_none()
                    && o.key == entry.key
                    && o.end == entry.end
                    && o.record.is_some())
        }) {
            return Ok(false);
        }
        self.owed.push(entry);
        if let Some(path) = self.path.as_deref()
            && let Err(e) = save_json(path, &self.owed)
        {
            self.owed.pop();
            return Err(e);
        }
        Ok(true)
    }

    /// Persist a post-removal deregistration, retiring any earlier `record: None` fallback for
    /// the same key and ending note in a single journal write (even if the exact generation was
    /// already staged). If that write fails and a fallback was already recorded, keep the
    /// fallback in memory and on disk and return it.
    pub fn record_after_remove(&mut self, entry: DeregisterOwed) -> DeregisterOwed {
        let existing_idx = self.owed.iter().position(|o| o.same_generation(&entry));
        let fallback_idx = if entry.record.is_some() {
            self.owed
                .iter()
                .position(|o| o.key == entry.key && o.record.is_none() && o.end == entry.end)
        } else {
            None
        };
        if let Some(idx) = existing_idx {
            let existing = self.owed[idx].clone();
            if fallback_idx.is_some() {
                let mut next = self.owed.clone();
                next.retain(|o| !(o.key == entry.key && o.record.is_none() && o.end == entry.end));
                match self.path.as_deref().map(|path| save_json(path, &next)) {
                    None | Some(Ok(())) => self.owed = next,
                    Some(Err(e)) => tracing::warn!("retiring fallback deregistration owed: {e}"),
                }
            }
            return existing;
        }
        let mut next = self.owed.clone();
        if entry.record.is_some() {
            next.retain(|o| !(o.key == entry.key && o.record.is_none() && o.end == entry.end));
        }
        next.push(entry.clone());
        match self.path.as_deref().map(|path| save_json(path, &next)) {
            None | Some(Ok(())) => {
                self.owed = next;
                entry
            }
            Some(Err(e)) => {
                tracing::warn!("saving the deregistrations owed: {e}");
                if let Some(idx) = fallback_idx {
                    self.owed[idx].clone()
                } else {
                    self.owed = next;
                    entry
                }
            }
        }
    }

    /// Remove a staged entry when local removal failed and kept the tree on disk.
    pub fn unstage(&mut self, key: &str, record: Option<&TreeRecord>, end: u64) {
        let probe = DeregisterOwed {
            repo: String::new(),
            issue: 0,
            review: false,
            end,
            key: key.to_string(),
            record: record.cloned(),
            deferred: false,
            error: None,
            tries: 0,
        };
        let before = self.owed.len();
        self.owed.retain(|o| !o.same_generation(&probe));
        if self.owed.len() != before {
            save_logged(self.path.as_deref(), &self.owed, "the deregistrations owed");
        }
    }

    /// Mark an owed generation as deferred after local deletion succeeded.
    pub fn defer(&mut self, entry: &DeregisterOwed, error: &str) {
        let error = cap_error(error);
        match self.owed.iter_mut().find(|o| o.same_generation(entry)) {
            Some(o) => {
                o.deferred = true;
                o.error = Some(error);
                o.tries += 1;
            }
            None => {
                let mut added = entry.clone();
                added.deferred = true;
                added.error = Some(error);
                added.tries = 1;
                self.owed.push(added);
            }
        }
        save_logged(self.path.as_deref(), &self.owed, "the deregistrations owed");
    }

    /// Settle one generation after `tree_del_of` succeeds (or confirms it is gone/superseded).
    pub fn settle(&mut self, entry: &DeregisterOwed) {
        let before = self.owed.len();
        self.owed.retain(|o| {
            !(o.same_generation(entry)
                || (entry.record.is_some()
                    && o.key == entry.key
                    && o.record.is_none()
                    && o.end == entry.end))
        });
        if self.owed.len() != before {
            save_logged(self.path.as_deref(), &self.owed, "the deregistrations owed");
        }
    }
}

fn load_json<T: DeserializeOwned>(path: &Path, what: &str) -> Vec<T> {
    match read_json(path) {
        Ok(o) => o,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            tracing::warn!(path = %path.display(), "ignoring {what}: {e}");
            Vec::new()
        }
    }
}

fn save_logged<T: Serialize>(path: Option<&Path>, items: &[T], what: &str) {
    if let Some(path) = path
        && let Err(e) = save_json(path, items)
    {
        tracing::warn!("saving {what}: {e}");
    }
}

fn save_json<T: Serialize>(path: &Path, items: &[T]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(items)?)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> std::io::Result<Vec<T>> {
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
        assert!(Cleanup::load(p).is_empty());
    }

    #[test]
    fn owed_deregistrations_keep_separate_generations() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("cleanup/w1.deregister.json");
        let t = TaskKey {
            repo: "demo".into(),
            issue: 7,
        };
        let rec = |created_at: &str, seq: u64| TreeRecord {
            host: "build-1".into(),
            seat: hgl_ai_proto::Seat::new("w1").unwrap(),
            task: t.clone(),
            review: false,
            path: String::new(),
            branch: None,
            created_at: created_at.into(),
            size_bytes: 0,
            families: Vec::new(),
            class: None,
            class_seq: None,
            seq: Some(seq),
            handoff_seq: Some(seq),
            assign_seq: Some(seq),
            assign_done_seq: None,
            sequence_start: None,
        };
        let mut q = DeregisterQueue::load(p.clone());
        assert!(
            q.stage(&t, false, 2, "build-1.w1.demo-7".into(), Some(rec("t1", 1)))
                .unwrap()
        );
        let a = q.list()[0].clone();
        q.defer(&a, "registry lock busy");
        assert!(
            q.stage(&t, false, 5, "build-1.w1.demo-7".into(), Some(rec("t2", 3)))
                .unwrap()
        );
        let b = q.list()[1].clone();
        q.defer(&b, "registry lock busy");
        let reloaded = DeregisterQueue::load(p.clone());
        assert_eq!(reloaded.list().len(), 2);
        let mut q = reloaded;
        q.settle(&b);
        assert_eq!(q.list().len(), 1);
        assert_eq!(q.list()[0].record.as_ref().unwrap().seq, Some(1));
        q.settle(&a);
        assert!(DeregisterQueue::load(p).list().is_empty());
    }

    #[test]
    fn stage_write_error_keeps_queue_unchanged() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("cleanup/w1.deregister.json");
        let tmp_blocker = p.with_extension("json.tmp");
        std::fs::create_dir_all(&tmp_blocker).unwrap();
        let t = TaskKey {
            repo: "demo".into(),
            issue: 9,
        };
        let mut q = DeregisterQueue::load(p.clone());
        let err = q
            .stage(&t, false, 2, "build-1.w1.demo-9".into(), None)
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::IsADirectory);
        assert!(q.list().is_empty());
    }

    #[test]
    fn record_after_remove_replaces_fallback_atomically_and_retains_on_error() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("cleanup/w1.deregister.json");
        let t = TaskKey {
            repo: "demo".into(),
            issue: 10,
        };
        let mut q = DeregisterQueue::load(p.clone());
        assert!(
            q.stage(&t, false, 7, "build-1.w1.demo-10".into(), None)
                .unwrap()
        );
        let rec = TreeRecord {
            host: "build-1".into(),
            seat: hgl_ai_proto::Seat::new("w1").unwrap(),
            task: t.clone(),
            review: false,
            path: String::new(),
            branch: None,
            created_at: "t1".into(),
            size_bytes: 0,
            families: Vec::new(),
            class: None,
            class_seq: None,
            seq: Some(6),
            handoff_seq: Some(6),
            assign_seq: Some(6),
            assign_done_seq: None,
            sequence_start: None,
        };
        let exact = DeregisterOwed {
            repo: t.repo.clone(),
            issue: t.issue,
            review: false,
            end: 7,
            key: "build-1.w1.demo-10".into(),
            record: Some(rec),
            deferred: false,
            error: None,
            tries: 0,
        };

        // Block writing the journal update: fallback remains intact on disk and in memory.
        let tmp_blocker = p.with_extension("json.tmp");
        std::fs::create_dir_all(&tmp_blocker).unwrap();
        let kept = q.record_after_remove(exact.clone());
        assert!(kept.record.is_none());
        assert_eq!(q.list().len(), 1);
        assert!(q.list()[0].record.is_none());
        assert_eq!(DeregisterQueue::load(p.clone()).list().len(), 1);
        assert!(DeregisterQueue::load(p.clone()).list()[0].record.is_none());

        // Clear the blocker: one atomic write replaces the fallback with the exact record.
        std::fs::remove_dir(&tmp_blocker).unwrap();
        let stored = q.record_after_remove(exact);
        assert_eq!(stored.record.as_ref().unwrap().seq, Some(6));
        assert_eq!(q.list().len(), 1);
        assert_eq!(q.list()[0].record.as_ref().unwrap().seq, Some(6));
        let reloaded = DeregisterQueue::load(p);
        assert_eq!(reloaded.list().len(), 1);
        assert_eq!(reloaded.list()[0].record.as_ref().unwrap().seq, Some(6));
    }

    #[test]
    fn try_owe_scoped_returns_write_error() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("cleanup/w1.json");
        std::fs::create_dir_all(p.with_extension("json.tmp")).unwrap();
        let t = TaskKey {
            repo: "demo".into(),
            issue: 11,
        };
        let mut c = Cleanup::load(p);
        let err = c.try_owe_scoped(&t, false, 3, "blocked", None).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::IsADirectory);
    }

    #[test]
    fn record_after_remove_retires_fallback_even_when_exact_already_exists() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("cleanup/w1.deregister.json");
        let t = TaskKey {
            repo: "demo".into(),
            issue: 12,
        };
        let rec = TreeRecord {
            host: "build-1".into(),
            seat: hgl_ai_proto::Seat::new("w1").unwrap(),
            task: t.clone(),
            review: false,
            path: String::new(),
            branch: None,
            created_at: "t1".into(),
            size_bytes: 0,
            families: Vec::new(),
            class: None,
            class_seq: None,
            seq: Some(6),
            handoff_seq: Some(6),
            assign_seq: Some(6),
            assign_done_seq: None,
            sequence_start: None,
        };
        let exact = DeregisterOwed {
            repo: t.repo.clone(),
            issue: t.issue,
            review: false,
            end: 8,
            key: "build-1.w1.demo-12".into(),
            record: Some(rec),
            deferred: false,
            error: None,
            tries: 0,
        };
        let fallback = DeregisterOwed {
            repo: t.repo.clone(),
            issue: t.issue,
            review: false,
            end: 8,
            key: "build-1.w1.demo-12".into(),
            record: None,
            deferred: false,
            error: None,
            tries: 0,
        };
        // Seed both exact and fallback entries in the journal (as after a crash/restart).
        save_json(&p, &[exact.clone(), fallback]).unwrap();

        let mut q = DeregisterQueue::load(p.clone());
        let stored = q.record_after_remove(exact);
        assert_eq!(stored.record.as_ref().unwrap().seq, Some(6));
        assert_eq!(q.list().len(), 1);
        assert_eq!(q.list()[0].record.as_ref().unwrap().seq, Some(6));
        let reloaded = DeregisterQueue::load(p);
        assert_eq!(reloaded.list().len(), 1);
        assert_eq!(reloaded.list()[0].record.as_ref().unwrap().seq, Some(6));
    }
}
