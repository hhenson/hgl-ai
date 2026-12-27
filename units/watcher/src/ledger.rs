//! The watcher's incident ledger (`doc.watcher.ledger`), moved from v2
//! `crates/gh/src/coord/fleet_health.rs` (`Ledger`, `Fault`, `round`).
//!
//! Each active stall is recorded under its incident key with a fixed `event_id` before
//! `evt.watcher.stall.v2` is published, so a crash or redelivery resends under the same
//! id. Absent keys clear. Gate `not_run_wait` keys keep the work `ids` already named, so
//! new work not run on the same `(repo, pr, head, main)` reopens reporting.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use hgl_ai_kit::clock::{parse_stamp, utc_stamp};
use hgl_ai_kit::{Draft, Hub, HubError, Revision};
use serde::{Deserialize, Serialize};
use serde_json::{Value, to_value};

use crate::checks::FirstSeen;
use crate::checks::idle::IdleSnapshot;
use crate::schema;
use crate::stall::Stall;

pub const LEDGER_KEY: &str = "doc.watcher.ledger";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub next: u64,
    #[serde(default)]
    pub active: BTreeMap<String, Fault>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub first_seen: FirstSeen,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub schedules: BTreeMap<String, String>,
    #[serde(default)]
    pub idle: IdleSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
    /// Fixed when the fault is first seen (or reopened); reused on retry.
    pub event_id: String,
    pub since: String,
    pub notified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub gate_ids: BTreeSet<String>,
}

impl Ledger {
    pub fn is_empty(&self) -> bool {
        self.next == 0
            && self.active.is_empty()
            && self.first_seen.is_empty()
            && self.schedules.is_empty()
            && self.idle.seats.is_empty()
            && self.idle.checked_at.is_empty()
    }

    /// Reconcile `self.active` against `stalls` at `now`. Returns `true` if `self.active`
    /// or `self.next` changed.
    pub fn reconcile(&mut self, stalls: &[Stall], now: DateTime<Utc>) -> bool {
        self.reconcile_scoped(stalls, now, |_| true)
    }

    fn reconcile_scoped(
        &mut self,
        stalls: &[Stall],
        now: DateTime<Utc>,
        in_scope: impl Fn(&str) -> bool,
    ) -> bool {
        let mut current: BTreeMap<&str, &Stall> = BTreeMap::new();
        for stall in stalls {
            current.entry(stall.key.as_str()).or_insert(stall);
        }
        let before = self.active.len();
        self.active
            .retain(|k, _| !in_scope(k) || current.contains_key(k.as_str()));
        let mut changed = self.active.len() != before;
        let since = utc_stamp(now);
        for (key, stall) in current {
            match self.active.get_mut(key) {
                None => {
                    let event_id = format!("stall-{since}-{}", self.next);
                    self.next += 1;
                    self.active.insert(
                        key.to_owned(),
                        Fault {
                            event_id,
                            since: since.clone(),
                            notified: false,
                            notified_at: None,
                            level: stall.level_tag.clone(),
                            gate_ids: stall.gate_ids.iter().cloned().collect(),
                        },
                    );
                    changed = true;
                }
                Some(fault) => {
                    let new_gate_work =
                        stall.gate_ids.iter().any(|id| !fault.gate_ids.contains(id));
                    let level_changed = stall.level_tag.is_some() && fault.level != stall.level_tag;
                    let repeat_due = stall.repeat_every.is_some_and(|every| {
                        fault.notified
                            && fault
                                .notified_at
                                .as_deref()
                                .and_then(parse_stamp)
                                .is_some_and(|at| now - at >= every)
                    });
                    if new_gate_work || level_changed || repeat_due {
                        let event_id = format!("stall-{since}-{}", self.next);
                        self.next += 1;
                        fault.event_id = event_id;
                        fault.notified = false;
                        fault.level = stall.level_tag.clone();
                        fault.gate_ids.extend(stall.gate_ids.iter().cloned());
                        changed = true;
                    }
                }
            }
        }
        changed
    }
}

pub async fn load(hub: &dyn Hub) -> Result<(Ledger, Revision), HubError> {
    let Some(doc) = hub.doc_get(LEDGER_KEY).await? else {
        return Ok((Ledger::default(), Revision(0)));
    };
    let ledger: Ledger = serde_json::from_value(doc.value)
        .map_err(|e| HubError::Invalid(format!("invalid {LEDGER_KEY}: {e}")))?;
    Ok((ledger, doc.revision))
}

pub async fn save(
    hub: &dyn Hub,
    ledger: &Ledger,
    revision: Revision,
) -> Result<Revision, HubError> {
    let value = to_value(ledger).expect("ledger encodes");
    if revision == Revision(0) {
        hub.doc_create(LEDGER_KEY, value).await
    } else {
        hub.doc_update(LEDGER_KEY, value, revision).await
    }
}

/// Reconcile, persist before publish, publish every unannounced stall as
/// `evt.watcher.stall.v2`, and mark announced.
pub async fn publish_stalls(
    hub: &dyn Hub,
    ledger: &mut Ledger,
    revision: Revision,
    stalls: &[Stall],
    now: DateTime<Utc>,
    force_save: bool,
) -> Result<usize, HubError> {
    publish_scoped(hub, ledger, revision, stalls, now, force_save, |_| true).await
}

pub(crate) async fn publish_scoped(
    hub: &dyn Hub,
    ledger: &mut Ledger,
    mut revision: Revision,
    stalls: &[Stall],
    now: DateTime<Utc>,
    force_save: bool,
    in_scope: impl Fn(&str) -> bool,
) -> Result<usize, HubError> {
    let reconciled = ledger.reconcile_scoped(stalls, now, in_scope);
    if (reconciled || force_save) && !(revision == Revision(0) && ledger.is_empty()) {
        revision = save(hub, ledger, revision).await?;
    }
    let mut by_key: BTreeMap<&str, &Stall> = BTreeMap::new();
    for s in stalls {
        by_key.entry(s.key.as_str()).or_insert(s);
    }
    let stamp = utc_stamp(now);
    let mut published = 0;
    let mut first_err: Option<HubError> = None;
    for (key, fault) in &mut ledger.active {
        if fault.notified {
            continue;
        }
        let Some(stall) = by_key.get(key.as_str()) else {
            continue;
        };
        let (contract, version) = stall.contract();
        if !schema::accepts(contract, &stall.body) {
            let why = format!("{key}: invalid {contract}");
            first_err.get_or_insert(HubError::Invalid(why));
            continue;
        }
        let mut draft = Draft::new("evt.watcher.stall", stall.body.clone())
            .v(version)
            .id(&fault.event_id);
        if let Some(about) = &stall.about {
            draft = draft.about(about.clone());
        }
        match hub.publish(draft).await {
            Ok(_) => {
                fault.notified = true;
                fault.notified_at = Some(stamp.clone());
                published += 1;
            }
            Err(e) => {
                tracing::warn!(key, "publishing evt.watcher.stall: {e}");
                first_err.get_or_insert(e);
            }
        }
    }
    if published > 0 {
        let _ = save(hub, ledger, revision).await?;
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(published),
    }
}

/// Assemble a possibly multi-part `doc.state.unit.<name>` document (`doc.state.unit.v1`).
pub async fn read_unit_doc(hub: &dyn Hub, unit: &str) -> Result<Option<Value>, HubError> {
    let base = format!("doc.state.unit.{unit}");
    let Some(first) = hub.doc_get(&base).await? else {
        return Ok(None);
    };
    if !schema::accepts("doc.state.unit.v1", &first.value)
        || first.value["unit"].as_str() != Some(unit)
        || first.value.get("part").is_some()
    {
        return Err(HubError::Invalid(format!(
            "{base} is not a valid first part"
        )));
    }
    if first.value["withdrawn"].as_bool() == Some(true) {
        return Ok(None);
    }
    let count = first.value["parts"].as_u64().unwrap_or(1);
    if count <= 1 {
        return Ok(Some(first.value));
    }
    let set_id = first.value["set_id"].as_str();
    let folded = &first.value["folded"];
    let mut overrides = first.value["overrides"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut aside = first.value["aside"].as_array().cloned().unwrap_or_default();
    for n in 2..=count {
        let Some(part) = hub.doc_get(&format!("{base}.{n}")).await? else {
            return Err(HubError::Invalid(format!(
                "{base}.{n} is missing from a {count}-part unit document"
            )));
        };
        if part.value["withdrawn"].as_bool() == Some(true)
            || !schema::accepts("doc.state.unit.v1", &part.value)
            || part.value["part"].as_u64() != Some(n)
            || part.value["unit"].as_str() != Some(unit)
            || part.value["set_id"].as_str() != set_id
            || &part.value["folded"] != folded
        {
            return Err(HubError::Invalid(format!(
                "{base}.{n} does not match part 1"
            )));
        }
        if let Some(o) = part.value["overrides"].as_array() {
            overrides.extend(o.iter().cloned());
        }
        if let Some(a) = part.value["aside"].as_array() {
            aside.extend(a.iter().cloned());
        }
    }
    let mut merged = first.value;
    merged["overrides"] = Value::Array(overrides);
    merged["aside"] = Value::Array(aside);
    Ok(Some(merged))
}
