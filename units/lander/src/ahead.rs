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
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(crate) struct Position {
    pub member: Admission,
    pub stack: String,
    pub jobs: Vec<Job>,
    pub compiled: bool,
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
    pub retry: Option<Time>,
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

impl Book {
    pub fn running(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| !r.compiled && !r.jobs.is_empty())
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

    pub fn landed(&mut self, tip: &str) {
        if let Some(last) = self.rows.iter().position(|r| r.member.staged.merge == tip) {
            self.retired
                .extend(self.rows.drain(..=last).flat_map(|r| r.jobs));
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
        let stack = if changed || same == 0 {
            hub::new_id()
        } else {
            self.rows[same - 1].stack.clone()
        };
        self.rows.extend(members[same..].iter().map(|m| Position {
            member: m.clone(),
            stack: stack.clone(),
            jobs: Vec::new(),
            compiled: false,
        }));
    }
}
