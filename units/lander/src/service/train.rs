//! Form a train, send its gate and land it. A repository with units has one gate for the
//! units of all members, and a decision of its own (`landing-attempt.v4`,
//! or v7 and v9 where scoped marks are written).
use super::*;
use crate::journal::{Admission, Cost, Held, MemberCheck, TrainGate, TrainJobs, TrainWork};

mod dispatch;
mod form;
mod land;
mod members;
mod preview;
mod settle;
mod survey;
#[allow(unused_imports)]
use land::*;
pub(super) mod ahead;
mod aside;
pub(super) mod capacity;
mod formation;
mod isolate;
mod passed;
mod proof;
mod recheck;
mod review;
mod solo;
use formation::{Tip, UnitPair};
use proof::Proof;

enum Progress {
    Waiting,
    Narrow(Probe),
    Passed(Box<TrainWork>),
}

pub(super) enum Formation<'a> {
    All,
    Pinned(&'a TrainGate),
    Later,
}
use crate::landing::lander_identity;

#[derive(Debug)]
pub(super) enum PrefixConflict {
    Included,
    Merge(BlockingMember),
}

#[derive(Clone, Debug, serde::Serialize)]
pub(super) struct BlockingMember {
    pr: u64,
    head: String,
    request: String,
}

impl std::fmt::Display for PrefixConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Included => f.write_str("head already included in the train"),
            Self::Merge(member) => write!(f, "conflicts with #{} in the train", member.pr),
        }
    }
}

impl std::error::Error for PrefixConflict {}

#[derive(Default)]
struct Probe {
    failures: Vec<plan::TrainFailure>,
    passes: Vec<crate::builds::DispatchPass>,
}

/// Only immutable Git results survive a look. Keep at most one prefix per ask.
pub(super) struct Merges {
    main: String,
    head: String,
    tree: String,
    staged: Option<Staged>,
    paths: Option<BTreeSet<String>>,
}

impl Merges {
    pub(super) fn matches(&self, main: &str, ask: &LandAsk) -> bool {
        self.main == main && self.head == ask.head
    }
}

#[derive(Default)]
pub(super) struct Train {
    live: Option<Batch>,
    pub(super) compiling: bool,
    notes: BTreeMap<u64, String>,
    /// Why an earlier formation left out a member of the next train.
    passed_over: BTreeMap<u64, String>,
    failed_compile: Option<(usize, plan::TrainFailure)>,
    members: Vec<Admission>,
    paths: Vec<BTreeSet<String>>,
    member_paths: Vec<crate::tier::MemberPaths>,
    plan_only: bool,
    planned: Vec<UnitPair>,
    targets: Vec<GateUnit>,
    /// Of each unit and platform of `targets`, once all of them passed.
    proofs: Vec<crate::builds::DispatchPass>,
    gate: bool,
    dispatch: bool,
    active: usize,
    refusals: u64,
    pub(super) passed: bool,
    pub(super) again: bool,
    draining: Option<String>,
    /// That gate has finished, and stays until the forge has read labels again: its pulls.
    rereads: BTreeSet<u64>,
    isolating: Option<String>,
    /// Why the train waits for a person, for the health check.
    pub(super) alarm: Option<String>,
    /// The same where `figures.red_builds` is the reason, for the log and `land status`.
    pub(super) held: Option<Held>,
    /// What the gate waits for, where that is more than running work.
    refused: Option<String>,
}

impl<'a> Candidate<'a> {
    fn new(
        ask: &'a LandAsk,
        answered: Asked,
        view: View,
        judged: &Judged,
        alone: bool,
        flow: Option<&crate::flow::Flow>,
    ) -> Self {
        Self {
            alone,
            flow: flow.cloned(),
            ask,
            answered,
            view,
            unit: judged.targets[0].unit.clone(),
            scope: judged.scope.clone(),
            rows: judged.rows.clone(),
        }
    }
}
