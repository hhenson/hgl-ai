//! Each prefix catches up independently. Never evaluate the previous copy on error.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hgl_ai_kit::hub::{Held, HeldDocs};
use hgl_ai_kit::{Hub, HubError, Seat, Time, key_token};
use serde_json::Value;

use super::{
    HOST_CONTRACTS, HOST_PREFIX, PR_PREFIX, Picture, SEAT_PREFIX, TASK_PREFIX, TESTER_PREFIX,
};
use crate::{checks, ledger, schema};

#[derive(Default)]
struct Prefix {
    held: Option<Held>,
    previous: HeldDocs,
    rejected: BTreeSet<String>,
}

impl Prefix {
    async fn newest(&mut self, hub: &dyn Hub, prefix: &str) -> Result<HeldDocs, HubError> {
        let held = match &self.held {
            Some(held) => held,
            None => self.held.insert(hub.doc_hold(prefix).await?),
        };
        held.newest().await
    }

    // The values are in key order, excluding rejected rows. Move unchanged values
    // into the new order without cloning or validating their JSON again.
    fn update(&mut self, docs: HeldDocs, contracts: &[&str], values: &mut Vec<Value>) {
        if Arc::ptr_eq(&docs, &self.previous) {
            return;
        }
        let mut old = std::mem::take(values).into_iter();
        let mut previous = self.previous.iter().peekable();
        let mut rejected = BTreeSet::new();
        'rows: for (key, doc) in docs.iter() {
            while let Some((name, prior)) = previous.next_if(|(name, _)| *name <= key) {
                let value = (!self.rejected.contains(name)).then(|| old.next().unwrap());
                if Arc::ptr_eq(prior, doc) {
                    if let Some(value) = value {
                        values.push(value);
                    } else {
                        rejected.insert(key.clone());
                    }
                    continue 'rows;
                }
            }
            if schema::first(contracts, &doc.value).is_some() {
                values.push(doc.value.clone());
            } else {
                rejected.insert(key.clone());
            }
        }
        self.previous = docs;
        self.rejected = rejected;
    }
}

#[derive(Default)]
pub(super) struct Cache {
    prefixes: BTreeMap<&'static str, Prefix>,
    pub picture: Picture,
}

#[derive(Debug, Default)]
pub(super) struct Unknown {
    pub faults: BTreeMap<String, String>,
    // PR and head for which the current task join cannot be established.
    uncertain_reviews: BTreeSet<String>,
    uncertain_rounds: BTreeSet<String>,
}

impl Unknown {
    pub fn any(&self, prefix: &str) -> bool {
        self.faults.keys().any(|key| key.starts_with(prefix))
    }

    fn row(&self, prefix: &str, name: &str) -> bool {
        self.faults.contains_key(prefix) || self.faults.contains_key(&format!("{prefix}{name}"))
    }

    fn task_known(&self, reference: &str) -> bool {
        let Some((repo, issue)) = reference.rsplit_once('#') else {
            return !self.any(TASK_PREFIX);
        };
        key_token(repo).is_ok_and(|token| !self.row(TASK_PREFIX, &format!("{token}.{issue}")))
    }

    pub fn seat_known(&self, seat: &str) -> bool {
        // State accepts both raw and escaped legacy names. Structured
        // seats already carry the canonical key.
        !self.row(SEAT_PREFIX, seat)
            && (seat.contains('.')
                || key_token(seat).is_ok_and(|token| !self.row(SEAT_PREFIX, &token)))
    }

    fn worker_known(&self, worker: &str, round: bool) -> bool {
        let Ok(Seat::Worker { repo, issue, .. }) = Seat::from_key(worker) else {
            return !self.any(TASK_PREFIX) && !self.any(SEAT_PREFIX);
        };
        let task = format!("{repo}#{issue}");
        self.task_known(&task)
            && if round {
                !self.uncertain_rounds.contains(&task)
            } else {
                self.seat_known(worker)
            }
    }

    // The first matching seat in document order wins. An unreadable row
    // cannot change that choice if a readable worker already preceded it.
    pub fn index_rounds(
        &mut self,
        tasks: &[Value],
        seats: &[Value],
        now: Time,
        limit: Option<chrono::TimeDelta>,
    ) {
        self.uncertain_rounds.clear();
        let Some(limit) = limit else { return };
        if !self.any(SEAT_PREFIX) {
            return;
        }
        let mut missing = BTreeMap::new();
        for name in self
            .faults
            .keys()
            .filter_map(|key| key.strip_prefix(SEAT_PREFIX))
        {
            if let Ok(Seat::Worker { repo, issue, .. }) = Seat::from_key(name) {
                missing.entry(format!("{repo}#{issue}")).or_insert(name);
            }
        }
        let all = self.faults.contains_key(SEAT_PREFIX);
        for seat in seats {
            if missing.is_empty() {
                break;
            }
            let parts = &seat["parts"];
            let (Some(repo), Some(issue)) = (parts["repo"].as_str(), parts["issue"].as_u64())
            else {
                continue;
            };
            let task = format!("{repo}#{issue}");
            if parts["kind"] == "worker"
                && let Some(failed) = missing.get(&task)
                && let Some(key) = checks::parts_key(parts)
                && key.as_str() < *failed
            {
                missing.remove(&task);
            }
        }
        if !all && missing.is_empty() {
            return;
        }
        for task in tasks {
            if task["workers"].as_array().is_some_and(|ws| !ws.is_empty())
                || checks::overdue_push(task, now, limit).is_none()
            {
                continue;
            }
            if let (Some(repo), Some(issue)) = (task["repo"].as_str(), task["issue"].as_u64()) {
                let id = format!("{repo}#{issue}");
                if all || missing.contains_key(&id) {
                    self.uncertain_rounds.insert(id);
                }
            }
        }
    }

    fn review_id(pr: &Value) -> Option<String> {
        Some(format!(
            "{}#{}:{}",
            pr["repo"].as_str()?,
            pr["number"].as_u64()?,
            pr["head"].as_str()?
        ))
    }

    fn index_reviews(&mut self, prs: &[Value]) {
        self.uncertain_reviews.clear();
        if !self.any(TASK_PREFIX) {
            return;
        }
        for pr in prs {
            if pr["draft"] == true {
                continue;
            }
            let Some(id) = Self::review_id(pr) else {
                continue;
            };
            let Ok(repo) = key_token(pr["repo"].as_str().unwrap_or_default()) else {
                self.uncertain_reviews.insert(id);
                continue;
            };
            // Without an issue, any rejected task in the repo could carry
            // this PR number and head, including an open gate.
            let unknown = match pr["task"]["issue"].as_u64() {
                Some(issue) => self.row(TASK_PREFIX, &format!("{repo}.{issue}")),
                None => {
                    self.faults.contains_key(TASK_PREFIX)
                        || self.any(&format!("{TASK_PREFIX}{repo}."))
                }
            };
            if unknown {
                self.uncertain_reviews.insert(id);
            }
        }
    }

    pub fn ready_known(&self, pr: &Value) -> bool {
        self.uncertain_reviews.is_empty()
            || Self::review_id(pr).is_some_and(|id| !self.uncertain_reviews.contains(&id))
    }

    fn pr_known(&self, tail: &str) -> bool {
        let Some((repo, number)) = tail.split(':').next().and_then(|id| id.rsplit_once('#')) else {
            return !self.any(PR_PREFIX);
        };
        key_token(repo).is_ok_and(|token| !self.row(PR_PREFIX, &format!("{token}.{number}")))
    }

    // Can absence of this incident be trusted? Use the same scope when
    // a check infers a stall from missing data or available capacity.
    pub fn reconciles(&self, key: &str) -> bool {
        if self.faults.is_empty() {
            return true;
        }
        let (kind, tail) = key.split_once(':').unwrap_or((key, ""));
        match kind {
            "disk" | "reboot-pending" | "missing-bridge" | "stale-bridge" | "stuck-bridge" => {
                let host = tail.split(':').next().unwrap_or_default();
                key_token(host).is_ok_and(|token| !self.row(HOST_PREFIX, &token))
                    && (kind == "disk" || kind == "reboot-pending" || !self.any(SEAT_PREFIX))
            }
            "test-queue-idle" => tail
                .split(':')
                .next()
                .is_some_and(|host| !self.row(TESTER_PREFIX, host)),
            "ready-stalled" | "ready-review-gate" => {
                self.pr_known(tail)
                    && tail
                        .rsplit_once(':')
                        .is_some_and(|(id, _)| !self.uncertain_reviews.contains(id))
            }
            "not-run-wait" if tail.starts_with("gate:") => self.pr_known(&tail["gate:".len()..]),
            "not-run-wait" => tail
                .split(':')
                .nth(1)
                .is_some_and(|seat| self.seat_known(seat)),
            "forge-aside" => !self.any("doc.state.unit.forge"),
            "unread-inbox" => {
                self.seat_known(tail)
                    && key_token(tail)
                        .is_ok_and(|token| !self.row(SEAT_PREFIX, &format!("control.{token}")))
                    && !self.any(TASK_PREFIX)
            }
            "unbound-work" => tail.rsplit_once(':').is_some_and(|(task, role)| {
                !self.any(SEAT_PREFIX)
                    && if role == "impl" {
                        !self.any(TASK_PREFIX)
                    } else {
                        self.task_known(task)
                    }
            }),
            "bound-after-task" | "handover-open" | "round-end-owed" => tail
                .split(':')
                .next()
                .is_some_and(|worker| self.worker_known(worker, kind == "round-end-owed")),
            "priority-evidence" => self.task_known(tail),
            "assigned-idle" => {
                !self.any(HOST_PREFIX)
                    && tail.split_once(':').is_some_and(|(seat, rest)| {
                        self.seat_known(seat)
                            && rest
                                .split(':')
                                .next()
                                .is_some_and(|task| self.task_known(task))
                    })
            }
            "dispatch-idle" => {
                !self.any(HOST_PREFIX) && !self.any(SEAT_PREFIX) && !self.any(TASK_PREFIX)
            }
            _ => true,
        }
    }
}

impl Cache {
    pub async fn refresh(&mut self, hub: &dyn Hub, live: bool) {
        let p = &mut self.picture;
        let faults = &mut p.unknown.faults;
        faults.clear();
        for (prefix, contracts, values) in [
            (HOST_PREFIX, &HOST_CONTRACTS[..], &mut p.hosts),
            (SEAT_PREFIX, &["doc.state.seat.v2"], &mut p.seats),
            (TASK_PREFIX, &["doc.state.task.v1"], &mut p.tasks),
            (PR_PREFIX, &["doc.state.pr.v1"], &mut p.prs),
            (TESTER_PREFIX, &["doc.tester.resources.v1"], &mut p.testers),
        ] {
            let source = self.prefixes.entry(prefix).or_default();
            let result = if live {
                source.newest(hub, prefix).await
            } else {
                // One-shot commands can run through a relay without doc_hold.
                read_once(hub, prefix, faults).await
            };
            match result {
                Ok(docs) => {
                    source.update(docs, contracts, values);
                    for key in &source.rejected {
                        faults.insert(key.clone(), format!("expected {}", contracts.join(" or ")));
                    }
                }
                Err(e) => {
                    faults.insert(prefix.to_owned(), e.to_string());
                    values.clear();
                    source.previous = HeldDocs::default();
                    source.rejected.clear();
                }
            }
        }
        p.forge_unit = match ledger::read_unit_doc(hub, "forge").await {
            Ok(doc) => doc,
            Err(e) => {
                faults.insert("doc.state.unit.forge".into(), e.to_string());
                None
            }
        };
        p.unknown.index_reviews(&p.prs);
    }
}

async fn read_once(
    hub: &dyn Hub,
    prefix: &str,
    faults: &mut BTreeMap<String, String>,
) -> Result<HeldDocs, HubError> {
    let mut docs = BTreeMap::new();
    for key in hub.doc_keys(prefix).await? {
        match hub.doc_get(&key).await {
            Ok(Some(doc)) => {
                docs.insert(key, Arc::new(doc));
            }
            Ok(None) => {}
            Err(e) => {
                faults.insert(key, e.to_string());
            }
        }
    }
    Ok(Arc::new(docs))
}
