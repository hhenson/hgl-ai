//! The coordinator's dispatch snapshot in HGL_STATE/caps. Contains no tree paths.
use crate::{Seat, TaskClass, TaskKey, check_head};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const KEY: &str = "caps";

#[derive(Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub observed: i64,
    pub cadence_secs: u64,
    /// Notes folded through this stream sequence. Dispatch adds the tail under a lease.
    pub through: u64,
    /// Reservations at the cursor, including active trees and turns. Dispatch
    /// checks for a newer end or a current tree before counting queued work.
    pub pending: Vec<Assignment>,
    pub repos: BTreeMap<String, Row>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Assignment {
    pub task: TaskKey,
    pub seat: Seat,
    pub seq: u64,
    pub class: Option<TaskClass>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Row {
    pub cap: Option<u32>,
    pub main: Option<String>,
    pub count: usize,
    pub pulls: Vec<Pull>,
    /// Counted tasks without an open pull request.
    pub tasks: Vec<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Pull {
    pub number: u64,
    pub head: String,
    /// Only local head branches bind an implementor tree.
    pub branch: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<Release>,
    pub ready: bool,
    pub clean: bool,
    pub exempt: bool,
    pub reason: String,
}

/// What dispatch can reuse only at an unchanged head and main.
#[derive(Clone, Serialize, Deserialize)]
pub struct Release {
    pub authors: Vec<crate::Family>,
    pub skipped_verdicts: bool,
}

impl Row {
    pub fn total(&self) -> usize {
        self.tasks.len() + self.pulls.iter().filter(|p| !p.clean && !p.exempt).count()
    }

    pub fn available(&self) -> bool {
        self.cap.is_none_or(|cap| self.count < cap as usize)
    }
}

impl Snapshot {
    pub fn read(text: &str, now: i64) -> Option<Self> {
        let value: Self = serde_json::from_str(text).ok()?;
        let age = u64::try_from(now.checked_sub(value.observed)?).ok()?;
        (value.cadence_secs > 0
            && age <= value.cadence_secs.checked_mul(2)?
            && value.repos.values().all(|r| {
                r.count == r.total()
                    && r.pulls.iter().all(|p| {
                        p.number > 0
                            && (!p.clean
                                || (check_head(&p.head).is_ok()
                                    && r.main.as_deref().is_some_and(|m| check_head(m).is_ok())))
                    })
            }))
        .then_some(value)
    }
}
