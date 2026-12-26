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

use hgl_ai_bus::{DeliveryStamp, power::DisplacedTree};
use hgl_ai_proto::{Seat, TaskKey, check_task_repo};
use serde::{Deserialize, Serialize};

/// No successful save may exceed the read limit.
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
    #[serde(default, skip_serializing_if = "is_zero")]
    pub end_stream: i128,
    /// Expected branch or review head for a branch-scoped landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    /// A cumulative review owns cleanup of this exact generation, including
    /// deregistration after the local task file has gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<DisplacedTree>,
    /// The last error, one line.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// Zero until the first removal result is committed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tries: u32,
    /// At the size limit, replace error and tries with a smaller completion
    /// marker. Only the receipt remains due, even if a new tree appears.
    #[serde(default, rename = "ok", skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
}

fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

impl Owed {
    fn targets(&self, task: &TaskKey, review: bool) -> bool {
        !self.done
            && self.audit.is_none()
            && self.review == review
            && self.issue == task.issue
            && self.repo == task.repo
    }

    // Even with an empty error, "ok":true fits in the space of "tries":1.
    fn mark_done(&mut self) {
        self.error.clear();
        self.tries = 0;
        self.expected = None;
        self.done = true;
    }

    pub fn recovery_id(&self, seat: &Seat) -> String {
        format!(
            "cleanup/{seat}/{}/{}/retry/{}/{}/{}",
            self.end_stream, self.end, self.review, self.repo, self.issue
        )
    }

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

/// A pending publication is independent of the checkout. In particular, taking
/// the tree over for a new turn must not discard an earlier cleanup result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub task: TaskKey,
    pub id: String,
    pub body: String,
    /// On the original stream the receipt must follow its end. After
    /// restart a different stream can hold it at a lower sequence.
    #[serde(skip)]
    pub search_after: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Cleanup {
    #[serde(skip)]
    path: Option<PathBuf>,
    owed: Vec<Owed>,
    receipts: Vec<Receipt>,
    #[serde(skip)]
    dirty: bool,
}

impl Cleanup {
    pub fn load(path: PathBuf) -> std::io::Result<Cleanup> {
        let mut cleanup = match read(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Cleanup::default(),
            Err(e) => return Err(e),
        };
        cleanup.path = Some(path);
        Ok(cleanup)
    }

    pub fn pending(&self, task: &TaskKey, review: bool, stamp: DeliveryStamp) -> bool {
        self.owed.iter().any(|o| {
            o.audit.is_none() && o.task() == *task && o.review == review && o.stamp() >= stamp
        })
    }

    /// The durable intent owns recovery even if the process stops between
    /// removing the directory and committing the detailed receipt.
    pub fn begin_removal(
        &mut self,
        task: &TaskKey,
        review: bool,
        stamp: DeliveryStamp,
        expected: Option<&str>,
    ) -> std::io::Result<()> {
        self.flush()?;
        let intent = Owed {
            repo: task.repo.clone(),
            issue: task.issue,
            review,
            end: stamp.seq,
            end_stream: stamp.stream_created,
            expected: expected.map(str::to_owned),
            audit: None,
            error: "interrupted before the result was recorded".into(),
            tries: 0,
            done: false,
        };
        let previous = self
            .owed
            .iter()
            .position(|o| o.targets(task, review))
            .map(|i| (i, self.owed.remove(i)));
        self.owed.push(intent);
        if let Err(error) = self.write() {
            self.owed.pop();
            if let Some((i, old)) = previous {
                self.owed.insert(i, old);
            }
            return Err(error);
        }
        Ok(())
    }

    /// Reconcile an interrupted removal before replay can ACK the end or
    /// start another turn that would take ownership of the directory.
    pub fn recover_missing(
        &mut self,
        task: &TaskKey,
        missing: impl Fn(bool) -> bool,
    ) -> std::io::Result<bool> {
        let mut recovered = false;
        for item in &mut self.owed {
            if item.tries == 0 && item.targets(task, item.review) && missing(item.review) {
                item.mark_done();
                recovered = true;
            }
        }
        if recovered {
            self.save()?;
        }
        Ok(recovered)
    }

    pub fn receipts(&self) -> Vec<Receipt> {
        self.receipts.clone()
    }

    pub fn record(&mut self, receipt: Receipt) -> std::io::Result<()> {
        if !self.receipts.iter().any(|r| r.id == receipt.id) {
            self.receipts.push(receipt);
        }
        self.save()
    }

    /// A full journal must drain even when the receipt is larger than
    /// the original entry. The compact form drops the old error, scope and
    /// attempt count, and keeps the complete identity for deduplication.
    pub fn complete(&mut self, item: &Owed, receipt: Receipt) -> std::io::Result<()> {
        self.forget(&item.task(), item.review);
        match self.record(receipt) {
            Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => {
                // save restored the last durable snapshot.
                let Some(o) = self.owed.iter_mut().find(|o| *o == item) else {
                    return Err(e);
                };
                o.mark_done();
                self.save()
            }
            result => result,
        }
    }

    pub fn completed(&self) -> Vec<Owed> {
        self.owed.iter().filter(|o| o.done).cloned().collect()
    }

    pub fn reported(&mut self, seat: &Seat, id: &str) {
        self.receipts.retain(|r| r.id != id);
        self.owed.retain(|o| !o.done || o.recovery_id(seat) != id);
        self.save_logged();
    }

    pub fn flush(&mut self) -> std::io::Result<()> {
        if self.dirty {
            self.save()?;
        }
        Ok(())
    }

    pub fn list(&self) -> Vec<Owed> {
        self.owed.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.owed.is_empty() && self.receipts.is_empty() && !self.dirty
    }

    /// Invalid removals owe only a report. Both tree types for an ending note share one.
    pub fn invalid_reports(&self) -> BTreeSet<(TaskKey, DeliveryStamp)> {
        self.owed
            .iter()
            .filter(|o| o.is_invalid_removal())
            .map(|o| (o.task(), o.stamp()))
            .collect()
    }

    pub fn settle_invalid_report(&mut self, task: &TaskKey, end: DeliveryStamp) {
        self.owed
            .retain(|o| !(o.is_invalid_removal() && o.stamp() == end && o.task() == *task));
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
            done: false,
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
        self.save_logged();
    }

    /// Stage the failure for the same commit as the initial receipt.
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
        match self.owed.iter_mut().find(|o| o.targets(task, review)) {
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
                done: false,
            }),
        }
        self.dirty = true;
    }

    /// The removal of `task`'s tree is done, or no longer owed.
    pub fn settle(&mut self, task: &TaskKey, review: bool) {
        if self.forget(task, review) {
            self.save_logged();
        }
    }

    /// Stage a completed removal for the same commit as its recovery receipt.
    pub fn forget(&mut self, task: &TaskKey, review: bool) -> bool {
        let before = self.owed.len();
        self.owed.retain(|o| !o.targets(task, review));
        self.owed.len() != before
    }

    fn save_logged(&mut self) {
        if let Err(e) = self.save() {
            tracing::warn!("saving the removals owed: {e}");
        }
    }

    fn save(&mut self) -> std::io::Result<()> {
        let result = self.write();
        self.dirty = result.is_err();
        // Retrying the same oversized snapshot can never make room. The
        // new end stays unacknowledged while older entries drain.
        if result
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::FileTooLarge)
            && let Some(path) = &self.path
        {
            *self = Self::load(path.clone())?;
        }
        result
    }

    fn write(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        // Preserve the original array format when no publications are pending.
        let bytes = if self.receipts.is_empty() {
            serde_json::to_vec(&self.owed)?
        } else {
            serde_json::to_vec(self)?
        };
        if bytes.len() as u64 > MAX_FILE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                "cleanup journal over the size limit",
            ));
        }
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let tmp = path.with_extension("json.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(dir)?.sync_all()
    }
}

fn read(path: &Path) -> std::io::Result<Cleanup> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_FILE + 1)
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_FILE {
        return Err(std::io::Error::other("over the size limit"));
    }
    if buf.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'[') {
        Ok(Cleanup {
            owed: serde_json::from_slice(&buf)?,
            ..Cleanup::default()
        })
    } else {
        Ok(serde_json::from_slice(&buf)?)
    }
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
        let mut cleanup = Cleanup::load(path.clone()).unwrap();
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
        let stamp = DeliveryStamp {
            stream_created: 0,
            seq: 12,
        };
        assert_eq!(cleanup.invalid_reports(), [(task.clone(), stamp)].into());
        cleanup.settle_invalid_report(&task, stamp);

        let saved = Cleanup::load(path).unwrap();
        assert!(saved.invalid_reports().is_empty());
        assert_eq!(saved.audit(&task, 12), Some(tree));
    }

    #[test]
    fn a_failed_read_or_oversize_save_preserves_the_previous_journal() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("w1.json");
        let stamp = DeliveryStamp {
            stream_created: 10,
            seq: 40,
        };
        let task = |issue| TaskKey {
            repo: "demo".into(),
            issue,
        };
        let mut c = Cleanup::load(p.clone()).unwrap();
        c.owe(&task(1), false, stamp, "first");
        let old = d.path().join("saved");
        std::fs::rename(&p, &old).unwrap();
        std::fs::create_dir(&p).unwrap();
        assert!(Cleanup::load(p.clone()).is_err());
        std::fs::remove_dir(&p).unwrap();
        std::fs::rename(old, &p).unwrap();
        let mut c = Cleanup::load(p.clone()).unwrap();
        c.owe(&task(2), false, stamp, "second");
        let mut c = Cleanup::load(p.clone()).unwrap();
        assert_eq!(
            c.list().iter().map(Owed::task).collect::<Vec<_>>(),
            [task(1), task(2)]
        );
        let length = std::fs::metadata(&p).unwrap().len();
        c.owed[0]
            .error
            .push_str(&"x".repeat((MAX_FILE - length) as usize));
        c.save().unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().len(), MAX_FILE);
        c.owe_scoped(&task(3), false, stamp, "third", None);
        assert!(c.flush().is_err());
        assert_eq!(Cleanup::load(p.clone()).unwrap().owed.len(), 2);
        assert_eq!(c.owed.len(), 2);
        c.settle(&task(1), false);
        c.owe(&task(3), false, stamp, "third");
        assert_eq!(Cleanup::load(p).unwrap().owed.len(), 2);
    }

    #[test]
    fn an_oversize_initial_receipt_leaves_a_recoverable_scoped_intent() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("w1.json");
        let task = TaskKey {
            repo: "demo".into(),
            issue: 90,
        };
        let stamp = DeliveryStamp {
            stream_created: 10,
            seq: 42,
        };
        let mut c = Cleanup::load(path.clone()).unwrap();
        c.begin_removal(&task, false, stamp, Some("branch-a"))
            .unwrap();
        assert!(c.forget(&task, false));
        let result = c.record(Receipt {
            task: task.clone(),
            id: "initial".into(),
            body: "x".repeat(MAX_FILE as usize),
            search_after: stamp.seq,
        });
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::FileTooLarge);
        for mut journal in [c, Cleanup::load(path.clone()).unwrap()] {
            assert_eq!(journal.list()[0].expected.as_deref(), Some("branch-a"));
            assert!(journal.pending(&task, false, stamp));
            assert!(journal.recover_missing(&task, |review| !review).unwrap());
            journal.settle(&task, false);
            assert_eq!(Cleanup::load(path.clone()).unwrap().completed().len(), 1);
        }
    }

    #[test]
    fn owed_removals_survive_a_restart() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("cleanup/w1.json");
        let t = TaskKey {
            repo: "demo".into(),
            issue: 7,
        };
        let mut c = Cleanup::load(p.clone()).unwrap();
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
        let again = Cleanup::load(p.clone()).unwrap();
        let owed = again.list();
        assert_eq!(owed.len(), 1);
        assert_eq!(owed[0].stamp(), stamp);
        assert_eq!((owed[0].tries, owed[0].error.as_str()), (2, "again"));
        assert_eq!(owed[0].expected.as_deref(), Some("codex/q7-first"));
        let mut c = again;
        c.settle(&t, false);
        assert!(Cleanup::load(p).unwrap().is_empty());
    }
}
