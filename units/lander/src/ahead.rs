//! Durable compile ownership in the repository's fenced journal. A position
//! is the actual staged merge on its first parent, including the PR visit.
use crate::journal::Admission;
use hgl_ai_kit::{Time, hub};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(crate) struct Book {
    pub rows: Vec<Position>,
    pub retired: Vec<Job>,
    /// The drained suffix alone fences a new generation. A release
    /// left over from a landing cannot block its successor.
    #[serde(default)]
    pub fences: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub fresh: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<Stopped>,
}

/// A builder refused the plan of a compile. Nothing is compiled ahead by the same entry of
/// the settings again: each group has one build.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(crate) struct Stopped {
    pub build: String,
    pub why: String,
    /// The entry as JSON, so that a field that is new or gone damages no journal.
    pub entry: Value,
}

impl Stopped {
    pub fn alarm(&self) -> String {
        format!(
            "compiling ahead has stopped, each group has one build: {}: {}. Correct the build \
             recipe, then turn compile_ahead off and on or change its entry",
            self.build, self.why
        )
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(crate) struct Position {
    pub member: Admission,
    pub stack: String,
    pub jobs: Vec<Job>,
    pub compiled: bool,
    /// A finished position whose replacement has not yet acquired a slot.
    #[serde(default)]
    pub waiting_slot: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(crate) struct Job {
    pub id: String,
    pub about: hub::About,
    pub body: Value,
    pub until: Time,
    pub sent: Time,
    pub accepted: bool,
    pub declined: bool,
    #[serde(default)]
    pub refusal: Option<String>,
    #[serde(default)]
    pub hold: Option<String>,
    pub retry: Option<Time>,
    #[serde(default)]
    pub retry_run: Option<Time>,
    pub gate: Option<Handoff>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(crate) struct Handoff {
    pub id: String,
    pub host: String,
    pub body: Value,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Send,
    Wait,
    Retry,
    Failed,
    Compiled,
    Admitted,
}

impl Job {
    pub fn build(&self) -> &str {
        self.body["id"].as_str().unwrap_or_default()
    }

    pub fn status(&self, record: Option<&Value>, now: Time, timeout: u32) -> Status {
        let late = now >= self.sent + crate::settings::seconds(timeout);
        if let Some(b) = record {
            if b["replaced"].is_object() || b["reservation_failed"] == true {
                return Status::Retry;
            }
            if b["status"] == "pass" && b["gate"].is_object() {
                return Status::Admitted;
            }
            if b["status"] == "fail" {
                return Status::Failed;
            }
            if self.declined
                || now >= self.until
                || !b["reservation_ended"].is_null()
                || matches!(b["status"].as_str(), Some("not-run" | "stopped"))
            {
                return Status::Retry;
            }
            if b["status"] == "pass" {
                return Status::Compiled;
            }
            if late { Status::Retry } else { Status::Wait }
        } else if self.declined || late || now >= self.until {
            Status::Retry
        } else if self.accepted {
            Status::Wait
        } else {
            Status::Send
        }
    }
}

impl Position {
    /// Whether this is the same admission, on the same commits.
    fn is_of(&self, m: &Admission) -> bool {
        self.member.request == m.request
            && self.member.visit == m.visit
            && self.member.staged == m.staged
            && self.member.targets == m.targets
    }
}

impl Book {
    /// The rows that are of these members, up to the first one that is not.
    pub fn prefix(&self, members: &[Admission]) -> impl Iterator<Item = &Position> {
        let pairs = self.rows.iter().zip(members);
        pairs
            .take_while(|(row, m)| row.is_of(m))
            .map(|(row, _)| row)
    }

    /// The compile requests of all rows.
    pub fn ids(&self) -> std::collections::BTreeSet<String> {
        let jobs = self.rows.iter().flat_map(|row| &row.jobs);
        jobs.map(|job| job.id.clone()).collect()
    }

    /// What stops this entry of the settings. One that was changed or is off has no stop.
    pub fn stop(&self, entry: Option<&crate::settings::CompileAhead>) -> Option<&Stopped> {
        let stopped = self.stopped.as_ref()?;
        (stopped.entry == entry?.entry()).then_some(stopped)
    }

    pub fn running(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| !r.compiled && !r.waiting_slot && !r.jobs.is_empty())
            .count()
    }

    /// A batch limit change can move a boundary without changing any
    /// of the synthetic commits. The comparison base still has to match.
    pub fn arrange(&mut self, members: &[Admission], front: usize, keep_tail: bool) {
        let split = self
            .rows
            .iter()
            .zip(members)
            .enumerate()
            .position(|(i, (row, _))| {
                let base = &members[if i < front { 0 } else { front }].staged.main;
                row.jobs.iter().any(|job| job.body["base"] != *base)
            });
        let new_stack = self.rows.len() <= front || split.is_some_and(|i| i <= front);
        self.align(members, keep_tail);
        if let Some(i) = split {
            let generation = hub::new_id();
            for row in &mut self.rows[i..] {
                self.retired.append(&mut row.jobs);
                row.stack.clone_from(&generation);
                row.compiled = false;
            }
        }
        if new_stack && members.len() > front {
            let generation = hub::new_id();
            for row in &mut self.rows[front..] {
                row.stack.clone_from(&generation);
            }
        }
    }

    pub fn reconcile(
        &mut self,
        members: &[Admission],
        front: usize,
        keep_tail: bool,
        platforms: &[String],
        checks: bool,
    ) {
        let mut cut = self
            .rows
            .iter()
            .zip(members)
            .enumerate()
            .take_while(|(i, (row, m))| {
                let base = &members[if *i < front { 0 } else { front }].staged.main;
                row.is_of(m)
                    && (row.jobs.is_empty()
                        || !m.targets.is_empty()
                        || row
                            .jobs
                            .iter()
                            .map(|j| crate::builds::platform(&j.body))
                            .eq(platforms.iter().cloned()))
                    && row.jobs.iter().all(|j| {
                        j.body["base"] == *base
                            && j.body["compile_only"]["quick_steps"]
                                .as_array()
                                .is_some_and(|q| {
                                    (q.first().is_some_and(|s| s == "checks-change")) == checks
                                })
                    })
            })
            .count();
        if keep_tail && cut == members.len() {
            cut = self.rows.len();
        }
        if cut < self.rows.len() {
            let was = self.retired.len();
            self.retired
                .extend(self.rows.drain(cut..).flat_map(|p| p.jobs));
            self.fresh = cut != 0;
            self.fences
                .extend(self.retired[was..].iter().map(|job| job.id.clone()));
        }
        if self.fences.is_empty() {
            self.arrange(members, front, keep_tail);
        }
    }

    pub fn landed(&mut self, tip: &str) {
        if let Some(last) = self.rows.iter().position(|r| r.member.staged.merge == tip) {
            self.retired
                .extend(self.rows.drain(..=last).flat_map(|r| r.jobs));
            self.fresh &= !self.rows.is_empty();
        }
    }

    pub fn align(&mut self, members: &[Admission], keep_tail: bool) {
        let same = self
            .rows
            .iter()
            .zip(members)
            .take_while(|(p, m)| {
                let a = &p.member;
                a.request == m.request
                    && a.visit == m.visit
                    && a.staged == m.staged
                    && a.targets == m.targets
            })
            .count();
        if keep_tail && same == members.len() {
            return;
        }
        let changed = same < self.rows.len();
        self.retired
            .extend(self.rows.drain(same..).flat_map(|r| r.jobs));
        if same == 0 || changed {
            self.fresh = same != 0;
        }
        if same == members.len() {
            return;
        }
        let stack = if std::mem::take(&mut self.fresh) || same == 0 {
            hub::new_id()
        } else {
            self.rows[same - 1].stack.clone()
        };
        self.rows.extend(members[same..].iter().map(|m| Position {
            member: m.clone(),
            stack: stack.clone(),
            jobs: Vec::new(),
            compiled: false,
            waiting_slot: false,
        }));
    }
}
