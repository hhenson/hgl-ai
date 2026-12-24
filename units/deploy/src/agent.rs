//! Durable decisions. Time and daemon observations are inputs, including on recovery.
use crate::proto::{HostKeys, Operation, SignedOrder};
use hgl_ai_kit::hub::{is_head, is_id as valid_id};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Daemon {
    pub running_version: String,
    pub pid: u32,
    pub started_at: String,
    pub ready: bool,
    #[serde(default)]
    pub work: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Status {
    pub installed: String,
    pub previous: Option<String>,

    pub daemon: Option<Daemon>,
}
#[derive(Debug, PartialEq)]
pub enum Action {
    Install(String),
    Rollback(String),
}

#[derive(Serialize, Deserialize)]
struct Change {
    id: String,
    prior: String,
    target: String,
    reverting: bool,
    unready: Option<i64>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Outcome {
    pub state: String,
    pub signer: Option<String>,
    pub operation: Option<Operation>,
    pub repeated: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Journal {
    change: Option<Change>,

    pub results: BTreeMap<String, Outcome>,
    #[serde(default)]
    refusals: BTreeMap<String, Outcome>,
    pub dirty: BTreeSet<String>,
    // The newest retired order that has a sequence. Each older one is spent.
    #[serde(default)]
    floor: u64,
    // Short digests of the retired orders without a sequence.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    spent: BTreeSet<String>,
}

fn short(id: &str) -> String {
    let mut s = crate::digest(id);
    s.truncate(32);
    s
}

impl Journal {
    pub fn idle(&self) -> bool {
        self.change.is_none()
    }

    pub fn active(&self) -> impl Iterator<Item = &str> {
        self.change.iter().map(|c| c.id.as_str())
    }

    /// The newest order sequence that this journal has taken.
    pub fn newest(&self) -> u64 {
        self.results
            .keys()
            .filter_map(|id| crate::prune::sequence(id))
            .max()
            .unwrap_or_default()
            .max(self.floor)
    }

    /// Finished orders. Those without a sequence sort first, whatever their age.
    pub fn finished(&self) -> impl Iterator<Item = (Option<u64>, &str, &Outcome)> {
        self.results
            .iter()
            .filter(|(id, _)| self.active().all(|active| active != *id))
            .map(|(id, outcome)| (crate::prune::sequence(id), id.as_str(), outcome))
    }

    /// Replace a finished outcome with a record that refuses its order.
    /// Retire the oldest first: `floor` also refuses each order before it.
    pub fn retire(&mut self, id: &str) {
        self.dirty.remove(id);
        if self.results.remove(id).is_some_and(|o| o.signer.is_some()) {
            match crate::prune::sequence(id) {
                Some(n) => self.floor = self.floor.max(n),
                None => {
                    self.spent.insert(short(id));
                }
            }
        }
    }

    pub fn forget_refusals(&mut self) {
        for id in std::mem::take(&mut self.refusals).into_keys() {
            if !self.results.contains_key(&id) {
                self.dirty.remove(&id);
            }
        }
    }

    /// This order was taken before, whether or not its outcome is kept.
    pub fn taken(&self, id: &str) -> bool {
        self.results.get(id).is_some_and(|o| o.signer.is_some())
            || crate::prune::sequence(id).is_some_and(|n| n <= self.floor)
            || self.spent.contains(&short(id))
    }

    fn set(&mut self, id: &str, state: &str) {
        let result = self.results.entry(id.to_owned()).or_default();
        if result.state != state {
            result.state = state.into();
            self.dirty.insert(id.into());
        }
    }

    // Both kinds of report use the same hub key. Unverified input must never
    // overwrite an authenticated result or enter the replay check.
    pub fn report(&self, id: &str) -> &Outcome {
        self.results.get(id).unwrap_or_else(|| &self.refusals[id])
    }

    fn refuse(&mut self, id: &str, why: &str) {
        if self.results.contains_key(id) {
            return;
        }
        self.refusals.entry(id.into()).or_default().state = why.into();
        self.dirty.insert(id.into());
    }

    pub fn malformed(&mut self, payload: &[u8]) {
        // Even an unwrapped unsigned order should have a refusal under its ID.
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(payload)
            && let Some(id) = value
                .get("order")
                .unwrap_or(&value)
                .get("id")
                .and_then(|v| v.as_str())
            && valid_id(id)
        {
            self.refuse(id, "malformed or unsigned order");
        }
    }

    pub fn accept(
        &mut self,
        order: SignedOrder,
        label: &str,
        keys: &HostKeys,
        status: &Status,
    ) -> Option<Action> {
        let id = &order.order.id;
        if !valid_id(id) {
            return None;
        }
        let signer = match order.verify(label, keys) {
            Ok(()) => format!("install/{}", order.signer),
            Err(why) => {
                self.refuse(id, why);
                return None;
            }
        };
        // Older journals also stored refusals in results, without a signer.
        if let Some(outcome) = self.results.get_mut(id)
            && outcome.signer.is_some()
        {
            outcome.repeated = true;
            self.dirty.insert(id.clone());
            return None;
        }
        if self.taken(id) {
            return None;
        }
        self.results.insert(
            id.clone(),
            Outcome {
                signer: Some(signer),
                operation: Some(order.order.operation.clone()),
                ..Outcome::default()
            },
        );
        self.set(id, "applying");

        let op = &order.order.operation;
        if self.change.is_some() {
            self.set(id, "change in progress");
        } else if op.prior != status.installed {
            self.set(id, "wrong prior version");
        } else if !is_head(&op.version) || !is_head(&op.prior) || !crate::build_id(&op.build) {
            self.set(id, "invalid version or build");
        } else {
            self.change = Some(Change {
                id: id.clone(),
                prior: op.prior.clone(),
                target: op.version.clone(),
                reverting: false,
                unready: None,
            });
            return Some(Action::Install(op.version.clone()));
        }
        None
    }

    pub fn finish(&mut self, state: &str) {
        if let Some(change) = self.change.take() {
            self.set(&change.id, state);
        }
    }

    /// `most` is `ready_seconds`: how long a started daemon can be not ready.
    pub fn observe(&mut self, status: &Status, now: i64, most: u64) -> Option<Action> {
        let mut change = self.change.take()?;
        let id = &change.id;
        if change.reverting && status.installed == change.prior {
            self.set(id, "rolled back after readiness failure");
            return None;
        }
        if status.installed != change.target {
            self.set(id, "activation interrupted or superseded");
            return None;
        }
        let mut waiting = Vec::new();
        {
            let name = &self.results[id].operation.as_ref()?.unit;
            let since = &mut change.unready;
            match &status.daemon {
                Some(d) if d.running_version == change.target && d.ready => *since = None,
                Some(d) if d.running_version == change.target => {
                    let started = hgl_ai_kit::clock::parse_stamp(&d.started_at)
                        .map_or(now, |t| t.timestamp().min(now));
                    since.get_or_insert(started);
                    waiting.push(format!("{name} starting"));
                }
                Some(_) => {
                    *since = None;
                    waiting.push(format!("{name} draining"));
                }
                None => {
                    // A process can exit between observations without ever reporting.
                    since.get_or_insert(now);
                    waiting.push(format!("{name} absent"));
                }
            }
        }
        if waiting.is_empty() && !change.reverting {
            self.set(id, "running");
            return None;
        }
        if change.reverting
            || change
                .unready
                .is_some_and(|start| now.saturating_sub(start).max(0) as u64 >= most)
        {
            change.reverting = true;
            self.set(id, "rolling back");
            let action = Action::Rollback(change.target.clone());
            self.change = Some(change);
            return Some(action);
        }
        self.set(id, &format!("waiting: {}", waiting.join(", ")));
        self.change = Some(change);
        None
    }
}
