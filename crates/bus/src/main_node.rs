//! A main node never parks work. Its heartbeat and pending owner alerts share a
//! revision so a returning heartbeat cannot erase an unreported gap.
use super::*;
use crate::power::PowerEvent;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The coordinator can keep its own service label when the client is relabelled.
pub const COORDINATOR_REPORTER: &str = "coordinator";

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct MainNode {
    pub host: String,
    reporters: BTreeMap<String, (i64, bool)>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    sleeping: BTreeSet<String>,
    incident: bool,
    pub alerts: Vec<MainAlarm>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MainAlarm {
    pub id: u64,
    pub at: i64,
    pub explicit: bool,
    /// Previous sequence on the owner status subject, stored before publication.
    pub after: Option<u64>,
}

impl MainNode {
    pub fn last_seen(&self) -> Option<i64> {
        self.reporters.values().map(|(at, _)| *at).max()
    }

    fn has_client_reporters(&self) -> bool {
        self.reporters
            .keys()
            .chain(&self.sleeping)
            .any(|id| id != COORDINATOR_REPORTER)
    }

    fn gap(&self, now: i64) -> bool {
        self.last_seen()
            .is_some_and(|at| now.saturating_sub(at) >= HOSTS_TTL.as_secs() as i64)
    }

    fn expire_sleepers(&mut self, now: i64) -> bool {
        let before = self.sleeping.len();
        let last_sleeping = self
            .sleeping
            .iter()
            .filter_map(|id| self.reporters.get(id).map(|(at, _)| *at))
            .max();
        self.sleeping.retain(|id| {
            self.reporters
                .get(id)
                .is_some_and(|(at, _)| now.saturating_sub(*at) < HOSTS_TTL.as_secs() as i64)
        });
        // A reporter that stayed up beyond the last sleeper's heartbeat
        // distinguishes a later host-wide outage from the same sleep.
        if self.sleeping.is_empty() && before > 0 && self.last_seen() > last_sleeping {
            self.incident = false;
        }
        before != self.sleeping.len()
    }

    fn observe(&mut self, now: i64, revision: u64, sleep: bool) -> bool {
        if self.incident || !(sleep || self.gap(now)) {
            return false;
        }
        self.incident = true;
        self.alerts.push(MainAlarm {
            id: revision,
            at: if sleep {
                now
            } else {
                self.last_seen().expect("gap")
            },
            explicit: sleep,
            after: None,
        });
        true
    }

    pub fn record(&self) -> HostRecord {
        HostRecord {
            host: self.host.clone(),
            policy: hgl_ai_proto::NodePolicy {
                main_node: true,
                portable: self.reporters.values().any(|(_, laptop)| *laptop),
                can_sleep: false,
            },
            power: Default::default(),
            seats: vec![],
            bridge: None,
            accounts_capable: true,
            updated_at: self
                .last_seen()
                .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
                .map(hgl_ai_proto::utc_stamp)
                .unwrap_or_default(),
            memcap_gb: 0,
            work_root_free_gb: 0,
            min_free_gb: None,
            free_measured: false,
            seat_builds: None,
        }
    }
}

impl Bus {
    async fn update_main(
        &self,
        host: &str,
        mut change: impl FnMut(&mut MainNode, u64) -> bool,
    ) -> Result<()> {
        Seat::new(host)?;
        let key = format!("mainnode.{host}");
        for _ in 0..APPEND_ATTEMPTS {
            let (entry, rev) = self.state_last(&key).await?;
            let mut m = match entry {
                Some(e) => decode(&e.value, host)?,
                None => MainNode {
                    host: host.into(),
                    ..Default::default()
                },
            };
            if !change(&mut m, rev) {
                return Ok(());
            }
            let result = if m.last_seen().is_none() && m.alerts.is_empty() {
                self.state_update(&key, "", rev).await
            } else {
                self.state_replace(
                    &key,
                    &serde_json::to_string(&m).expect("main node encodes"),
                    rev,
                )
                .await
            };
            match result {
                Err(BusError::Conflict { .. }) => continue,
                r => return r.map(drop),
            }
        }
        Err(BusError::Conflict { key, expected: 0 })
    }

    pub async fn main_event(
        &self,
        host: &str,
        portable: bool,
        reporter: &str,
        event: PowerEvent,
        now: i64,
    ) -> Result<()> {
        self.update_main(host, |m, rev| {
            // Observe a gap before refreshing or pruning its last timestamp.
            m.expire_sleepers(now);
            m.observe(now, rev, event == PowerEvent::Sleep);
            match event {
                PowerEvent::Sleep => {
                    m.sleeping.insert(reporter.into());
                }
                PowerEvent::Wake => {
                    m.sleeping.remove(reporter);
                }
                PowerEvent::Heartbeat => {}
            }
            m.reporters
                .retain(|_, (at, _)| now.saturating_sub(*at) < HOSTS_TTL.as_secs() as i64);
            m.reporters.insert(reporter.into(), (now, portable));
            m.incident = !m.sleeping.is_empty();
            true
        })
        .await
    }

    pub async fn main_exit(&self, host: &str, reporter: &str) -> Result<()> {
        self.update_main(host, |m, _| {
            if m.sleeping.remove(reporter) && m.sleeping.is_empty() {
                m.incident = false;
            }
            m.reporters.remove(reporter).is_some()
        })
        .await
    }

    pub(crate) async fn main_has_client_reporters(&self, host: &str) -> Result<bool> {
        let Some(entry) = self.state_get(&format!("mainnode.{host}")).await? else {
            return Ok(false);
        };
        Ok(decode(&entry.value, host)?.has_client_reporters())
    }

    /// Both client services are stopped. Retire their bridge and builder
    /// incarnations while keeping the coordinator and any queued alerts.
    pub(crate) async fn main_retire_clients(&self, host: &str) -> Result<()> {
        self.update_main(host, |m, _| {
            if !m.has_client_reporters() {
                return false;
            }
            m.reporters.retain(|id, _| id == COORDINATOR_REPORTER);
            let was_sleeping = !m.sleeping.is_empty();
            m.sleeping.retain(|id| id == COORDINATOR_REPORTER);
            if was_sleeping && m.sleeping.is_empty() {
                m.incident = false;
            }
            true
        })
        .await
    }

    pub async fn main_check(&self, host: &str, now: i64) -> Result<()> {
        self.update_main(host, |m, rev| {
            let expired = m.expire_sleepers(now);
            m.observe(now, rev, false) || expired
        })
        .await
    }

    /// Advance only the alarm and anchor just inspected. Replays are harmless.
    pub async fn main_reported(
        &self,
        host: &str,
        id: u64,
        previous: Option<u64>,
        next: Option<u64>,
    ) -> Result<()> {
        self.update_main(host, |m, _| {
            let Some(alarm) = m.alerts.first_mut() else {
                return false;
            };
            if alarm.id != id || alarm.after != previous {
                return false;
            }
            if next.is_some() {
                alarm.after = next;
            } else {
                m.alerts.remove(0);
            }
            true
        })
        .await
    }

    pub async fn main_nodes(&self) -> Result<Vec<MainNode>> {
        let mut nodes = vec![];
        let store = self.store(&self.state, KV_STATE).await?;
        for key in kv_read::filtered_keys(self, store, "mainnode.*", |_| true).await? {
            if let Some(e) = self.state_get(&key).await? {
                nodes.push(decode(
                    &e.value,
                    key.strip_prefix("mainnode.").expect("filter"),
                )?);
            }
        }
        Ok(nodes)
    }
}

fn decode(s: &str, host: &str) -> Result<MainNode> {
    let m: MainNode =
        serde_json::from_str(s).map_err(|_| BusError::Nats("invalid main node record".into()))?;
    if m.host != host || Seat::new(&m.host).is_err() {
        return Err(BusError::Nats("invalid main node label".into()));
    }
    Ok(m)
}
