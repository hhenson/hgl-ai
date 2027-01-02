//! What the reviews of the tasks in hand claim, kept from pick to pick (#8334). A pick
//! leaves the other tasks the places that their reviews can take. Those of a task are
//! worked out again only when something that they go by has changed: its row, its labels
//! and seats, the rules, the review policy, main or the settings.
//!
//! Each pick compares all of these with its own reading, so a kept claim is the one that
//! this reading gives. When new work can go out stays as `reading.rs` has it.
use super::*;
use crate::{Candidate, LandingSettings, review_policy::PolicyDoc, tuning::Tuning};
use std::sync::Arc;

/// By role, the accounts and models that can take the review.
type Roles = BTreeMap<String, BTreeSet<allowance::Offered>>;

#[derive(Default)]
pub(super) struct Claims {
    /// The rules and settings that all of them are by.
    by: Option<((Revision, Time), LandingSettings, Tuning)>,
    pub of: BTreeMap<Task, Claimed>,
}

impl Claims {
    /// Drop what is by others than these.
    pub fn by(&mut self, rules: &Rules, landing: &LandingSettings, tuning: Tuning) {
        let same = self.by.as_ref().is_some_and(|(at, l, t)| {
            rules.at().as_ref() == Some(at) && l == landing && *t == tuning
        });
        if !same {
            self.of.clear();
            self.by = rules.at().map(|at| (at, landing.clone(), tuning));
        }
    }
}

/// The review of one task.
pub(super) struct Claimed {
    /// A row that is saved again is another one.
    pub row: Arc<Row>,
    /// The change whose review is due or out.
    pub candidate: Option<Candidate>,
    pub offers: Option<Offers>,
}

impl Claimed {
    pub fn new(row: &Arc<Row>, rules: &Rules, landing: &LandingSettings) -> Self {
        let step = row.review.current(&row.task, rules, landing);
        Self {
            row: row.clone(),
            candidate: step
                .and_then(|step| step.choice.ok())
                .filter(|candidate| candidate.assessment.review_receipt),
            offers: None,
        }
    }
}

pub(super) struct Offers {
    policy: u64,
    main: Option<String>,
    /// The task's own part of the snapshot.
    own: Snapshot,
    pub offers: Roles,
}

impl Offers {
    /// None: the policy could not be read, which another try can mend.
    pub fn new(doc: &PolicyDoc, main: Option<&str>, own: Snapshot, offers: &Roles) -> Option<Self> {
        doc.rows().is_ok().then(|| Self {
            policy: doc.revision(),
            main: main.map(str::to_owned),
            own,
            offers: offers.clone(),
        })
    }

    /// Whether they are what these give.
    pub fn hold(&self, doc: &PolicyDoc, main: Option<&str>, s: &Snapshot, task: &Task) -> bool {
        doc.rows().is_ok()
            && self.policy == doc.revision()
            && self.main.as_deref() == main
            && s.is_alone(task, &self.own)
    }
}
