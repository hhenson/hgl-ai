//! Controller/owner policy for starting work on seats with metered accounts.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{Seat, check_repo};
use hgl_ai_kit::clock::parse_stamp;
type Runtime = String;
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TaskKey {
    pub repo: String,
    pub issue: u64,
}
fn repo_key(s: &str) -> String {
    s.to_ascii_lowercase()
}
fn check_account(a: &str) -> Result<(), ()> {
    if a.len() == 12
        && a.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub guards: BTreeMap<Seat, Guard>,
    pub reservations: Vec<Reservation>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Guard {
    pub runtime: Runtime,
    pub profile: String,
    pub model: String,
    pub account: String,
    pub max_age_s: u64,
    pub limits: Vec<Limit>,
    #[serde(default)]
    pub waivers: Vec<Waiver>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limit {
    pub scope: String,
    pub window: String,
    /// An absent percentage still requires an observation and checks exhaustion.
    pub stop_at_pct: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Waiver {
    pub task: TaskKey,
    pub account: String,
    /// Forge comment on the task that records the owner's ruling.
    pub owner_comment: u64,
    /// The task must wait for this seat's account to recover.
    #[serde(default)]
    pub require_seat: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Reservation {
    pub id: String,
    pub runtime: Runtime,
    pub account: String,
    pub seat: Seat,
    pub since: String,
    /// An absent end keeps the reservation in effect until it is removed.
    pub until: Option<String>,
}

impl Policy {
    pub fn validate(&self) -> Result<(), &'static str> {
        let mut required_tasks = BTreeSet::new();
        for (seat, guard) in &self.guards {
            if seat.is_reserved()
                || !identifier(&guard.profile)
                || !identifier(&guard.model)
                || check_account(&guard.account).is_err()
                || guard.max_age_s == 0
                || guard.limits.is_empty()
            {
                return Err("invalid seat usage guard");
            }
            let mut limits = BTreeSet::new();
            for limit in &guard.limits {
                if !identifier(&limit.scope)
                    || !identifier(&limit.window)
                    || limit.stop_at_pct.is_some_and(|p| !(0.0 < p && p <= 100.0))
                    || !limits.insert((&limit.scope, &limit.window))
                {
                    return Err("invalid or duplicate usage limit");
                }
            }
            let mut tasks = BTreeSet::new();
            for waiver in &guard.waivers {
                if waiver.account != guard.account
                    || waiver.task.issue == 0
                    || check_repo(&waiver.task.repo).is_err()
                    || waiver.owner_comment == 0
                    || !tasks.insert((repo_key(&waiver.task.repo), waiver.task.issue))
                    || waiver.require_seat
                        && !required_tasks.insert((repo_key(&waiver.task.repo), waiver.task.issue))
                {
                    return Err("invalid or duplicate task usage waiver");
                }
            }
        }
        let mut ids = BTreeSet::new();
        for reservation in &self.reservations {
            let since = parse_stamp(&reservation.since);
            if !identifier(&reservation.id)
                || !ids.insert(&reservation.id)
                || reservation.seat.is_reserved()
                || check_account(&reservation.account).is_err()
                || since.is_none()
                || reservation
                    .until
                    .as_deref()
                    .is_some_and(|end| parse_stamp(end).is_none_or(|end| Some(end) <= since))
            {
                return Err("invalid or duplicate fallback reservation");
            }
        }
        Ok(())
    }

    /// Whether a guard of this login limits the model. A guard counts for its own
    /// model, and for every model of the login where one of its limits has the scope `all`.
    pub fn covers(&self, login: &str, runtime: &str, model: &str) -> bool {
        self.guards.values().any(|guard| {
            guard.profile == login
                && guard.runtime == runtime
                && (guard.model == model || guard.limits.iter().any(|l| l.scope == "all"))
        })
    }

    pub fn required_seat(&self, task: &TaskKey) -> Option<(&Seat, &Waiver)> {
        self.guards.iter().find_map(|(seat, guard)| {
            guard
                .waiver_for(task)
                .filter(|waiver| waiver.require_seat)
                .map(|waiver| (seat, waiver))
        })
    }
}

impl Guard {
    pub fn waiver_for(&self, task: &TaskKey) -> Option<&Waiver> {
        self.waivers.iter().find(|waiver| {
            waiver.account == self.account
                && waiver.task.issue == task.issue
                && repo_key(&waiver.task.repo) == repo_key(&task.repo)
        })
    }
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/+-".contains(&b))
}
