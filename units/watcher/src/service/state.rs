//! Each prefix catches up independently. Never evaluate the previous copy on error.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hgl_ai_kit::hub::{Held, HeldDocs};
use hgl_ai_kit::{Hub, HubError, key_token};
use serde_json::Value;

use super::{HOST_PREFIX, PR_PREFIX, Picture, SEAT_PREFIX, TASK_PREFIX};
use crate::{ledger, schema};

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
    fn update(&mut self, docs: HeldDocs, contract: &str, values: &mut Vec<Value>) {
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
            if schema::accepts(contract, &doc.value) {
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
}

impl Unknown {
    pub fn any(&self, prefix: &str) -> bool {
        self.faults.keys().any(|key| key.starts_with(prefix))
    }

    fn row(&self, prefix: &str, name: &str) -> bool {
        self.faults.contains_key(prefix) || self.faults.contains_key(&format!("{prefix}{name}"))
    }

    pub fn ready_known(&self, pr: &Value) -> bool {
        if !self.any(TASK_PREFIX) {
            return true;
        }
        let Some(issue) = pr["task"]["issue"].as_u64() else {
            return !self.faults.contains_key(TASK_PREFIX);
        };
        let Ok(repo) = key_token(pr["repo"].as_str().unwrap_or_default()) else {
            return false;
        };
        !self.row(TASK_PREFIX, &format!("{repo}.{issue}"))
    }

    fn pr_known(&self, tail: &str) -> bool {
        let Some((repo, number)) = tail.split(':').next().and_then(|id| id.rsplit_once('#')) else {
            return !self.any(PR_PREFIX);
        };
        key_token(repo).is_ok_and(|token| !self.row(PR_PREFIX, &format!("{token}.{number}")))
    }

    // Only negative observations need this guard. Positive observations from
    // valid siblings still enter the ledger. Joins can depend on a whole set.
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
            "ready-stalled" | "ready-review-gate" => self.pr_known(tail) && !self.any(TASK_PREFIX),
            "not-run-wait" if tail.starts_with("gate:") => self.pr_known(&tail["gate:".len()..]),
            "not-run-wait" => !self.any(SEAT_PREFIX),
            "forge-aside" => !self.any("doc.state.unit.forge"),
            "unread-inbox" | "unbound-work" | "bound-after-task" | "handover-open"
            | "round-end-owed" => !self.any(SEAT_PREFIX) && !self.any(TASK_PREFIX),
            "dispatch-idle" | "assigned-idle" | "priority-evidence" => {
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
        for (prefix, contract, values) in [
            (HOST_PREFIX, "doc.state.host.v1", &mut p.hosts),
            (SEAT_PREFIX, "doc.state.seat.v2", &mut p.seats),
            (TASK_PREFIX, "doc.state.task.v1", &mut p.tasks),
            (PR_PREFIX, "doc.state.pr.v1", &mut p.prs),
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
                    source.update(docs, contract, values);
                    for key in &source.rejected {
                        faults.insert(key.clone(), format!("expected {contract}"));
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
