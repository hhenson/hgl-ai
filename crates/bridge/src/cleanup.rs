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
use hgl_ai_proto::{Seat, TaskKey, TreeRecord, check_task_repo};
use serde::{Deserialize, Serialize};

/// Ordinary entries and receipts share 16 MiB. Allow a bounded proof
/// per entry in addition, so even a full legacy snapshot can be upgraded
/// in place. Keep both in the same atomic rename. Even the shortest
/// entry needs at least 40 bytes for repo, issue, review and end.
const MAX_FILE: u64 = 16 << 20;
const MAX_PROOF: u64 = 512;
const READ_LIMIT: u64 = MAX_FILE + (MAX_FILE / 40) * MAX_PROOF;

/// Identity retained across local removal and the registry CAS. A notes
/// stream replacement can reuse both creation and handoff sequences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutGeneration {
    created_at: String,
    created_stream: Option<i128>,
    seq: Option<u64>,
    notes_stream: Option<i128>,
    handoff_seq: Option<u64>,
    assign_seq: Option<u64>,
    // Sendback can clear assign_seq and advance notes_stream without
    // changing the completed assignment (including a legacy one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assign_done_stream: Option<i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assign_done_seq: Option<u64>,
}

impl From<&hgl_ai_proto::task_tree::TaskFile> for CheckoutGeneration {
    fn from(file: &hgl_ai_proto::task_tree::TaskFile) -> Self {
        Self {
            created_at: file.created_at.clone(),
            created_stream: file.created_stream,
            seq: file.seq,
            notes_stream: file.notes_stream,
            handoff_seq: file.handoff_seq,
            assign_seq: file.assign_seq,
            assign_done_stream: file.assign_done_stream,
            assign_done_seq: file.assign_done_seq,
        }
    }
}

impl CheckoutGeneration {
    // An older record may not yet have separated creation from the
    // handoff. As in TreeRecord::creation_position, only infer creation
    // when its sequence could belong to that stream.
    fn same_creation(&self, record: &TreeRecord) -> bool {
        self.created_at == record.created_at
            && self.seq == record.seq
            && (self.created_stream == record.created_stream
                || (record.created_stream.is_none()
                    && self.created_stream == record.notes_stream
                    && record.handoff_seq.is_none_or(|n| record.seq <= Some(n))))
    }

    fn admitted(&self, stream: Option<i128>, seq: Option<u64>) -> bool {
        seq.is_some() && (stream, seq) == (self.notes_stream, self.assign_seq)
    }

    /// A deferred completion write may catch up after the intent. No
    /// creation, handoff or assignment field can change under this exception.
    pub fn accepts_retry(&self, current: &Self) -> bool {
        if self == current {
            return true;
        }
        let done = (current.assign_done_stream, current.assign_done_seq);
        if done <= (self.assign_done_stream, self.assign_done_seq) || !self.admitted(done.0, done.1)
        {
            return false;
        }
        let mut repaired = self.clone();
        (repaired.assign_done_stream, repaired.assign_done_seq) = done;
        &repaired == current
    }

    // An unstamped assignment can predate the registry's assign_seq, or
    // tree_put may have missed its completion and both stamped handoffs.
    // The file retains that completion when the handoff clears assign_seq.
    fn completed_legacy_creation(&self, record: &TreeRecord) -> bool {
        let Some(seq) = self.seq else { return false };
        let Some(current) = self.notes_stream else {
            return false;
        };
        self.created_stream.is_none_or(|created| created < current)
            && self.created_at == record.created_at
            && record.seq == Some(seq)
            && record.created_stream.is_none()
            && record.handoff_position() == (None, Some(seq))
            && (self.assign_done_stream, self.assign_done_seq) == (None, Some(seq))
            && record.assign_done_stream.is_none()
            && record.assign_seq.is_none_or(|assigned| assigned == seq)
            && record.assign_done_seq.is_none_or(|done| done == seq)
    }

    pub fn matches(&self, record: &TreeRecord) -> bool {
        if self.completed_legacy_creation(record) {
            return true;
        }
        // The task file advances before tree_put. The registry may still
        // describe an earlier handoff of this creation. Never fold in a
        // newer assignment, even if a handoff sequence stayed unchanged.
        // finish_assign publishes the registry even if writing the local
        // completion failed. That completion must name this exact admission.
        if !self.same_creation(record)
            || ((record.assign_done_stream, record.assign_done_seq)
                > (self.assign_done_stream, self.assign_done_seq)
                && !self.admitted(record.assign_done_stream, record.assign_done_seq))
        {
            return false;
        }
        let local = self.handoff_seq.or(self.assign_seq).or(self.seq);
        let (stream, held) = record.handoff_position();
        match (stream, self.notes_stream) {
            (Some(a), Some(b)) if a != b => a < b,
            (Some(_), None) => false,
            _ => {
                // On the first stamped handoff unfinished_assign retains
                // only unfinished work. An older registry can still name
                // the completed legacy assignment cleared from the file.
                let cleared = stream.is_none()
                    && self.notes_stream.is_some()
                    && record.assign_done_stream.is_none()
                    && record.assign_seq <= record.assign_done_seq;
                held <= local && (record.assign_seq <= self.assign_seq || cleared)
            }
        }
    }
}

/// A failed retry of an interrupted intent still owes the initial report.
/// Reassignment retires only the removal, leaving that report deliverable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Failure {
    Retry,
    Retired,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailedStep {
    #[default]
    Removal,
    Save,
    #[serde(rename = "CAS")]
    Deregister,
}

impl FailedStep {
    fn is_removal(&self) -> bool {
        *self == Self::Removal
    }

    // Earlier journals recorded only whether the failure followed removal.
    fn read<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Stored {
            Step(FailedStep),
            After(bool),
        }
        Ok(match Stored::deserialize(d)? {
            Stored::Step(step) => step,
            Stored::After(true) => Self::Deregister,
            Stored::After(false) => Self::Removal,
        })
    }
}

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<CheckoutGeneration>,
    /// The checkout is gone. Only deregistration and publication remain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure: Option<Failure>,
    /// A later successful removal must not change the stage or diagnostic
    /// of the first failure while its report is still awaiting publication.
    #[serde(
        default,
        rename = "step",
        alias = "after",
        deserialize_with = "FailedStep::read",
        skip_serializing_if = "FailedStep::is_removal"
    )]
    pub failed_step: FailedStep,
    /// The pending failure's diagnostic, otherwise the last retry error.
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

/// A moved seat can owe a distinct result on each host for the same end.
pub fn cleanup_id(host: &str, seat: &Seat, stamp: DeliveryStamp) -> String {
    format!(
        "cleanup/{seat}/{}/{}/{host}",
        stamp.stream_created, stamp.seq
    )
}

impl Owed {
    fn removal(
        task: &TaskKey,
        review: bool,
        stamp: DeliveryStamp,
        expected: Option<&str>,
        error: String,
        tries: u32,
    ) -> Self {
        Self {
            repo: task.repo.clone(),
            issue: task.issue,
            review,
            end: stamp.seq,
            end_stream: stamp.stream_created,
            expected: expected.map(str::to_owned),
            audit: None,
            generation: None,
            local: None,
            failure: None,
            failed_step: FailedStep::Removal,
            error,
            tries,
            done: false,
        }
    }

    pub fn needs_removal(&self) -> bool {
        !self.done && self.failure != Some(Failure::Retired) && !self.is_invalid_removal()
    }

    fn targets(&self, task: &TaskKey, review: bool) -> bool {
        !self.done
            && self.failure != Some(Failure::Retired)
            && self.audit.is_none()
            && self.review == review
            && self.issue == task.issue
            && self.repo == task.repo
    }

    fn retire_failure(&mut self) {
        // Omitting tries pays for the longer Retired tag at capacity.
        self.failure = Some(Failure::Retired);
        self.tries = 0;
        self.generation = None;
        self.expected = None;
    }

    // Even with an empty error, "ok":true fits in the space of "tries":1.
    fn mark_done(&mut self) {
        if self.failure.is_none() {
            self.error.clear();
        }
        self.tries = 0;
        self.expected = None;
        self.generation = None;
        self.done = true;
    }

    pub fn report_bound(&self) -> Option<(i128, u64)> {
        (self.end_stream != 0).then_some((self.end_stream, self.end))
    }

    pub fn failure_id(&self, host: &str, seat: &Seat) -> String {
        format!("{}/failed", self.recovery_id(host, seat))
    }

    pub fn recovery_id(&self, host: &str, seat: &Seat) -> String {
        format!(
            "{}/retry/{}/{}/{}",
            cleanup_id(host, seat, self.stamp()),
            self.review,
            self.repo,
            self.issue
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
    /// Broker generation and tail before publication. Older journals lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<(i128, u64)>,
}

impl Receipt {
    /// All ordinary report IDs start with cleanup_id, including those
    /// reloaded from older journals. The publication tail can be much
    /// later than the end, even in another stream.
    pub fn end_stamp(&self) -> Option<DeliveryStamp> {
        let (_, suffix) = self.id.strip_prefix("cleanup/")?.split_once('/')?;
        let mut fields = suffix.split('/');
        Some(DeliveryStamp {
            stream_created: fields.next()?.parse().ok()?,
            seq: fields.next()?.parse().ok()?,
        })
    }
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
        generation: Option<CheckoutGeneration>,
    ) -> std::io::Result<()> {
        self.flush()?;
        let mut intent = Owed::removal(
            task,
            review,
            stamp,
            expected,
            "interrupted before the result was recorded".into(),
            0,
        );
        intent.generation = generation;
        let previous = self
            .owed
            .iter()
            .position(|o| o.targets(task, review))
            .map(|i| (i, self.owed.remove(i)));
        // A successor may acknowledge this end elsewhere. Keep the old
        // retry until its replacement and any unsent report commit together.
        if let Some((i, old)) = &previous
            && old.failure.is_some()
        {
            let mut report = old.clone();
            report.retire_failure();
            self.owed.insert(*i, report);
        }
        self.owed.push(intent);
        if let Err(error) = self.encode().and_then(|bytes| self.write(&bytes)) {
            self.owed.pop();
            if let Some((i, old)) = previous {
                if old.failure.is_some() {
                    self.owed[i] = old;
                } else {
                    self.owed.insert(i, old);
                }
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn for_task(&self, task: &TaskKey) -> Vec<Owed> {
        self.owed
            .iter()
            .filter(|o| o.targets(task, o.review) && !o.is_invalid_removal())
            .cloned()
            .collect()
    }

    /// An ordinary intent with generation proof can outlive local deletion
    /// even if the bridge stopped before recording the result.
    pub fn pending_deregistrations(&self) -> Vec<Owed> {
        self.owed
            .iter()
            .filter(|o| o.generation.is_some() && o.audit.is_none() && o.needs_removal())
            .cloned()
            .collect()
    }

    fn entry(&mut self, task: &TaskKey, review: bool, stamp: DeliveryStamp) -> Option<&mut Owed> {
        // Binding another legacy entry can compact the old diagnostic.
        self.owed
            .iter_mut()
            .find(|o| o.targets(task, review) && o.stamp() == stamp)
    }

    pub fn mark_removed(&mut self, item: &Owed) -> std::io::Result<()> {
        if let Some(o) = self.entry(&item.task(), item.review, item.stamp()) {
            o.mark_done();
            self.save()?;
        }
        Ok(())
    }

    pub fn record_local(
        &mut self,
        task: &TaskKey,
        review: bool,
        stamp: DeliveryStamp,
        details: String,
    ) -> std::io::Result<()> {
        let Some(o) = self.entry(task, review, stamp) else {
            return Err(std::io::Error::other("cleanup entry changed"));
        };
        o.local = Some(details);
        self.save_with_proof()
    }

    /// Save a legacy binding or completion repair before deleting the
    /// only local copy of the marker.
    pub fn bind_generation(
        &mut self,
        item: &mut Owed,
        generation: CheckoutGeneration,
    ) -> std::io::Result<()> {
        let Some(o) = self.entry(&item.task(), item.review, item.stamp()) else {
            return Err(std::io::Error::other("cleanup entry changed"));
        };
        o.generation = Some(generation);
        item.clone_from(o);
        self.save_with_proof()
    }

    /// Reclaim only enough already-reported diagnostics to fit a legacy
    /// binding. Never discard scope, identity or a pending failure.
    fn reclaim_diagnostics(&mut self, mut needed: usize) -> std::io::Result<()> {
        for prior in &mut self.owed {
            if needed == 0 {
                break;
            }
            if prior.tries > 0
                && prior.failure.is_none()
                && prior.audit.is_none()
                && !prior.error.is_empty()
            {
                let before = serde_json::to_vec(prior)?.len();
                prior.error.clear();
                needed = needed.saturating_sub(before - serde_json::to_vec(prior)?.len());
            }
        }
        Ok(())
    }

    pub fn retry_failed(
        &mut self,
        item: &Owed,
        step: FailedStep,
        error: &str,
    ) -> std::io::Result<()> {
        if item.tries > 0 {
            self.owe_scoped(&item.task(), item.review, item.stamp(), error, None);
            return self.save();
        }
        self.first_failure(&item.task(), item.review, item.stamp(), step, error)
    }

    // Commit the first failure before another target can defer the end.
    // Until the combined receipt is saved, this flag owns publication.
    pub fn first_failure(
        &mut self,
        task: &TaskKey,
        review: bool,
        stamp: DeliveryStamp,
        step: FailedStep,
        error: &str,
    ) -> std::io::Result<()> {
        // Even a full journal can replace the interruption diagnostic with
        // the compact failure flag and attempt count.
        let stage = |journal: &mut Self, diagnostic: &str| {
            let Some(o) = journal.entry(task, review, stamp) else {
                return Err(std::io::Error::other("cleanup entry changed"));
            };
            o.failure = Some(Failure::Retry);
            o.failed_step = step;
            o.tries = 1;
            o.error = diagnostic.into();
            journal.save()
        };
        match stage(self, error) {
            Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => stage(self, ""),
            result => result,
        }
    }

    pub fn record_end(
        &mut self,
        receipt: Receipt,
        stamp: DeliveryStamp,
        completed: Vec<bool>,
        failures: Vec<bool>,
    ) -> std::io::Result<()> {
        for review in completed {
            self.forget(&receipt.task, review);
        }
        for review in failures {
            if let Some(o) = self.entry(&receipt.task, review, stamp) {
                o.failure = None;
                o.failed_step = FailedStep::Removal;
            }
        }
        self.record(receipt)
    }

    pub fn failures(&self) -> Vec<Owed> {
        self.owed
            .iter()
            .filter(|o| o.failure.is_some())
            .cloned()
            .collect()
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
        if item.failure.is_some() {
            return self.mark_removed(item);
        }
        self.forget(&item.task(), item.review);
        match self.record(receipt) {
            Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => {
                // save restored the last durable snapshot.
                let Some(o) = self.entry(&item.task(), item.review, item.stamp()) else {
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

    pub fn reported(&mut self, host: &str, seat: &Seat, id: &str) {
        self.receipts.retain(|r| r.id != id);
        self.owed.retain_mut(|o| {
            if o.failure.is_some() && o.failure_id(host, seat) == id {
                o.failed_step = FailedStep::Removal;
                return o.failure.take() != Some(Failure::Retired);
            }
            !o.done || o.recovery_id(host, seat) != id
        });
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
            generation: None,
            local: None,
            failure: None,
            failed_step: FailedStep::Removal,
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
    #[cfg(test)]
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

    /// Update a retry without changing its original generation or scope.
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
                if o.failure.is_none() {
                    o.error = error;
                }
                o.tries += 1;
            }
            None => self
                .owed
                .push(Owed::removal(task, review, end, expected, error, 1)),
        }
        self.dirty = true;
    }

    /// The removal of `task`'s tree is done, or no longer owed.
    pub fn settle(&mut self, task: &TaskKey, review: bool) {
        if let Some(o) = self
            .owed
            .iter_mut()
            .find(|o| o.targets(task, review) && o.failure.is_some())
        {
            o.retire_failure();
        } else if !self.forget(task, review) {
            return;
        }
        self.save_logged();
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

    fn save_with_proof(&mut self) -> std::io::Result<()> {
        let mut bytes = self.encode()?;
        let excess = self.excess(bytes.len() as u64)?;
        if excess > 0 {
            self.reclaim_diagnostics(excess as usize)?;
            bytes = self.encode()?;
        }
        self.save_encoded(&bytes)
    }

    fn save(&mut self) -> std::io::Result<()> {
        self.save_encoded(&self.encode()?)
    }

    fn save_encoded(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let result = self.write(bytes);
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

    fn encode(&self) -> std::io::Result<Vec<u8>> {
        // Preserve the original array format when no publications are pending.
        Ok(if self.receipts.is_empty() {
            serde_json::to_vec(&self.owed)?
        } else {
            serde_json::to_vec(self)?
        })
    }

    /// Only the bytes occupied by actual proofs qualify for the reserve.
    /// Their allowance disappears with them, never funding new receipts.
    fn excess(&self, bytes: u64) -> std::io::Result<u64> {
        let mut excess = bytes.saturating_sub(MAX_FILE);
        for o in &self.owed {
            if excess == 0 {
                break;
            }
            let mut size = 0;
            if let Some(proof) = &o.generation {
                size += br#","generation":"#.len() + serde_json::to_vec(proof)?.len();
            }
            if let Some(details) = &o.local {
                size += br#","local":"#.len() + serde_json::to_vec(details)?.len();
            }
            excess = excess.saturating_sub(MAX_PROOF.min(size as u64));
        }
        Ok(excess.max(bytes.saturating_sub(READ_LIMIT)))
    }

    fn fits(&self, bytes: u64) -> std::io::Result<bool> {
        Ok(self.excess(bytes)? == 0)
    }

    fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if !self.fits(bytes.len() as u64)? {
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
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(dir)?.sync_all()
    }
}

fn read(path: &Path) -> std::io::Result<Cleanup> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    let file = std::fs::File::open(path)?;
    if file.metadata()?.len() > READ_LIMIT {
        return Err(std::io::Error::other("over the size limit"));
    }
    file.take(READ_LIMIT + 1).read_to_end(&mut buf)?;
    let cleanup = if buf.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'[') {
        Cleanup {
            owed: serde_json::from_slice(&buf)?,
            ..Cleanup::default()
        }
    } else {
        serde_json::from_slice(&buf)?
    };
    if !cleanup.fits(buf.len() as u64)? {
        return Err(std::io::Error::other("over the size limit"));
    }
    Ok(cleanup)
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

    fn scoped_intent() -> (tempfile::TempDir, TaskKey, DeliveryStamp, Cleanup) {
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
        c.begin_removal(&task, false, stamp, Some("branch-a"), None)
            .unwrap();
        (d, task, stamp, c)
    }

    #[test]
    fn an_oversize_initial_receipt_leaves_a_recoverable_scoped_intent() {
        let (_dir, task, stamp, mut c) = scoped_intent();
        let path = c.path.clone().unwrap();
        assert!(c.forget(&task, false));
        let result = c.record(Receipt {
            task: task.clone(),
            id: "initial".into(),
            body: "x".repeat(MAX_FILE as usize),
            position: Some((stamp.stream_created, stamp.seq)),
        });
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::FileTooLarge);
        for mut journal in [c, Cleanup::load(path.clone()).unwrap()] {
            assert_eq!(journal.list()[0].expected.as_deref(), Some("branch-a"));
            assert!(journal.pending(&task, false, stamp));
            journal.mark_removed(&journal.for_task(&task)[0]).unwrap();
            journal.settle(&task, false);
            assert_eq!(Cleanup::load(path.clone()).unwrap().completed().len(), 1);
        }
    }

    #[test]
    fn first_failure_fits_at_capacity_and_outlives_takeover() {
        let (_dir, task, _, mut journal) = scoped_intent();
        let path = journal.path.clone().unwrap();
        let free = MAX_FILE - std::fs::metadata(&path).unwrap().len();
        journal.owed[0]
            .expected
            .as_mut()
            .unwrap()
            .push_str(&"x".repeat(free as usize));
        journal.save().unwrap();
        let intent = journal.list().pop().unwrap();
        journal
            .retry_failed(&intent, FailedStep::Removal, &"y".repeat(1024))
            .unwrap();
        let mut journal = Cleanup::load(path.clone()).unwrap();
        assert_eq!(journal.failures().len(), 1);
        journal.settle(&task, false);
        let mut journal = Cleanup::load(path).unwrap();
        assert!(journal.for_task(&task).is_empty());
        let seat = Seat::new("w1").unwrap();
        journal.reported(
            "test",
            &seat,
            &journal.failures()[0].failure_id("test", &seat),
        );
        assert!(journal.is_empty());
    }

    #[test]
    fn a_full_journal_keeps_the_rejected_failure_before_a_later_closed() {
        let (_dir, task, stamp, mut journal) = scoped_intent();
        let path = journal.path.clone().unwrap();
        journal.owed[0].expected = None;
        let diagnostic = "x".repeat(100);
        journal
            .first_failure(&task, false, stamp, FailedStep::Removal, &diagnostic)
            .unwrap();
        let sibling = TaskKey {
            repo: task.repo.clone(),
            issue: 91,
        };
        journal.owe_scoped(&sibling, false, stamp, "retry", Some(""));
        let padding = MAX_FILE as usize - journal.encode().unwrap().len();
        journal.owed[1].expected = Some("x".repeat(padding));
        let proof = CheckoutGeneration {
            created_at: "20261215T000000Z".into(),
            created_stream: None,
            seq: Some(40),
            notes_stream: None,
            handoff_seq: Some(40),
            assign_seq: Some(40),
            assign_done_stream: None,
            assign_done_seq: None,
        };
        journal.owed[0].generation = Some(proof.clone());
        journal.save().unwrap();

        let next = DeliveryStamp { seq: 43, ..stamp };
        let result = journal.begin_removal(&task, false, next, None, Some(proof.clone()));
        let mut saved = Cleanup::load(path.clone()).unwrap();
        let failures = saved.failures();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].stamp(), stamp);
        assert_eq!(failures[0].error, diagnostic);
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::FileTooLarge);
        assert!(failures[0].needs_removal());
        assert_eq!(failures[0].generation.as_ref(), Some(&proof));
        assert_eq!(journal.for_task(&task), failures);

        let seat = Seat::new("w1").unwrap();
        // If a successor has already acknowledged 43, publishing the
        // failure on this host must still leave a retry for 42.
        saved.reported("test", &seat, &failures[0].failure_id("test", &seat));
        let mut saved = Cleanup::load(path.clone()).unwrap();
        let retry = saved.for_task(&task).pop().unwrap();
        assert_eq!(retry.stamp(), stamp);
        assert_eq!(retry.generation.as_ref(), Some(&proof));
        assert!(retry.needs_removal());
        assert!(saved.failures().is_empty());
        saved
            .begin_removal(&task, false, next, None, Some(proof))
            .unwrap();
        assert!(Cleanup::load(path).unwrap().pending(&task, false, next));
    }

    #[test]
    fn replacing_a_retry_commits_its_report_and_the_new_intent_together() {
        let (_dir, task, stamp, mut journal) = scoped_intent();
        let path = journal.path.clone().unwrap();
        journal
            .first_failure(&task, false, stamp, FailedStep::Removal, "blocked")
            .unwrap();
        let original = journal.list();
        let next = DeliveryStamp { seq: 43, ..stamp };
        let tmp = path.with_extension("json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        assert!(
            journal
                .begin_removal(&task, false, next, None, None)
                .is_err()
        );
        assert_eq!(journal.list(), original);
        assert_eq!(Cleanup::load(path.clone()).unwrap().list(), original);
        std::fs::remove_dir(tmp).unwrap();

        journal
            .begin_removal(&task, false, next, None, None)
            .unwrap();
        let saved = Cleanup::load(path).unwrap();
        let failures = saved.failures();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].stamp(), stamp);
        assert_eq!(failures[0].error, "blocked");
        assert!(!failures[0].needs_removal());
        let active = saved.for_task(&task);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].stamp(), next);
    }

    #[test]
    fn unsent_failure_keeps_its_stage_and_error_across_later_retries() {
        for step in [
            FailedStep::Removal,
            FailedStep::Save,
            FailedStep::Deregister,
        ] {
            let (_dir, task, stamp, mut journal) = scoped_intent();
            let path = journal.path.clone().unwrap();
            if step != FailedStep::Removal {
                journal
                    .record_local(&task, false, stamp, "removed".into())
                    .unwrap();
            }
            journal
                .first_failure(&task, false, stamp, step, "original")
                .unwrap();
            let item = journal.failures().pop().unwrap();
            journal
                .retry_failed(&item, FailedStep::Deregister, "later")
                .unwrap();
            if step == FailedStep::Removal {
                journal
                    .record_local(&task, false, stamp, "removed".into())
                    .unwrap();
            }
            journal.mark_removed(&item).unwrap();
            let saved = Cleanup::load(path).unwrap();
            let pending = &saved.failures()[0];
            assert_eq!(pending.error, "original");
            assert_eq!(pending.failed_step, step);
            assert!(pending.done);
        }
    }

    #[test]
    fn proof_space_cannot_be_spent_on_other_entries() {
        let (_dir, _, _, mut c) = scoped_intent();
        let base = c.encode().unwrap().len();
        let proof = CheckoutGeneration {
            created_at: "20261215T000000Z".into(),
            created_stream: Some(i128::MAX),
            seq: Some(u64::MAX),
            notes_stream: Some(i128::MAX),
            handoff_seq: Some(u64::MAX),
            assign_seq: Some(u64::MAX),
            assign_done_stream: Some(i128::MAX),
            assign_done_seq: Some(u64::MAX),
        };
        c.owed[0].generation = Some(proof);
        let size = MAX_FILE + (c.encode().unwrap().len() - base) as u64;
        assert!(c.fits(size).unwrap());
        assert!(!c.fits(size + 1).unwrap());
        c.owed[0].mark_done();
        assert!(!c.fits(MAX_FILE + 1).unwrap());
    }

    #[test]
    fn binding_reclaims_only_reported_diagnostics_until_the_proof_fits() {
        let (_dir, task, stamp, mut journal) = scoped_intent();
        journal
            .first_failure(&task, false, stamp, FailedStep::Removal, "pending")
            .unwrap();
        for issue in 91..=93 {
            journal.owe(
                &TaskKey {
                    repo: "demo".into(),
                    issue,
                },
                false,
                stamp,
                "x",
            );
        }
        let before = journal.encode().unwrap().len();
        journal.reclaim_diagnostics(13).unwrap();
        assert!(before - journal.encode().unwrap().len() >= 13);
        assert_eq!(journal.owed[0].error, "pending");
        assert_eq!(journal.owed[3].error, "x");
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
