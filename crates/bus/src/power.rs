//! A sleep-capable service has one file-backed record per process incarnation.
//! Its revision orders heartbeat, sleep, wake, retirement and expiry.
use super::*;
use hgl_ai_proto::{Power, build::BuilderRecord};
use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceRecord {
    Bridge(Box<HostRecord>),
    Builder(Box<BuilderRecord>),
}

impl ServiceRecord {
    pub fn power_mut(&mut self) -> &mut Power {
        match self {
            Self::Bridge(h) => &mut h.power,
            Self::Builder(b) => &mut b.power,
        }
    }
    /// Keep terminal controls, credentials and verbose tool diagnostics out of
    /// the public advertisement, which can outlive the producer.
    fn redact(&mut self) {
        use hgl_ai_proto::redact::single_line;
        match self {
            Self::Bridge(h) => {
                for seat in &mut h.seats {
                    seat.model = single_line(&seat.model, 128);
                    seat.effort = seat.effort.as_deref().map(|s| single_line(s, 64));
                }
            }
            Self::Builder(b) => {
                b.reason = b.reason.as_deref().map(|s| single_line(s, 256));
                // Tool names are preflight keys. Drop a name that would be redacted
                // so its altered form cannot match a different prerequisite.
                b.toolchains.retain(|name, version| {
                    *version = single_line(version, 128);
                    single_line(name, name.len()) == *name
                });
                b.missing_toolchains
                    .retain(|name| single_line(name, name.len()) == *name);
            }
        }
    }
    pub fn claim_names(&self) -> Vec<String> {
        match self {
            Self::Bridge(h) => h
                .seats
                .iter()
                .map(|s| hgl_ai_proto::seat_lock_key(&s.seat))
                .collect(),
            Self::Builder(b) => vec![hgl_ai_proto::build::builder_key(&b.label)],
        }
    }
}

/// Identifies an acquisition across refreshes and bucket recreation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub name: String,
    pub identity: i128,
    pub record: LockRecord,
}

impl Lease {
    pub fn claim(&self) -> Claim {
        Claim {
            name: self.name.clone(),
            identity: self.identity,
            record: self.record.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Presence {
    pub member: ServiceRecord,
    pub claims: Vec<Claim>,
    pub grace_secs: i64,
    /// Explicit sleep or the frozen state of a service undergoing recovery.
    pub power: Power,
    pub released: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<ActiveBuild>,
    /// Frozen before any expiry side effects. Contains no filesystem locations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Vec<DisplacedTree>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplacedTree {
    pub seat: Seat,
    pub task: TaskKey,
    pub review: bool,
    pub created_at: String,
    pub seq: Option<u64>,
    pub handoff_seq: Option<u64>,
}
impl From<&TreeRecord> for DisplacedTree {
    fn from(t: &TreeRecord) -> Self {
        Self {
            seat: t.seat.clone(),
            task: t.task.clone(),
            review: t.review,
            created_at: t.created_at.clone(),
            seq: t.seq,
            handoff_seq: t.handoff_seq,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveBuild {
    pub seq: u64,
    pub job: hgl_ai_proto::build::BuildJob,
}

impl Presence {
    pub fn effective(&self, written: i64, now: i64) -> Power {
        if self.power.awake() && now.saturating_sub(written) >= HOSTS_TTL.as_secs() as i64 {
            Power::PresumedAsleep {
                since: written,
                grace_until: written.saturating_add(self.grace_secs),
            }
        } else {
            self.power
        }
    }

    fn check(&self) -> Result<()> {
        let names = self.member.claim_names();
        match &self.member {
            ServiceRecord::Bridge(h) => {
                Seat::new(&h.host)
                    .map_err(|_| BusError::Nats("invalid power host label".into()))?;
                if h.policy.main_node
                    || h.seats
                        .iter()
                        .any(|s| s.role == hgl_ai_proto::Role::Controller)
                {
                    return Err(BusError::Nats(
                        "main node cannot reserve sleeping claims".into(),
                    ));
                }
                if !self.jobs.is_empty() {
                    return Err(BusError::Nats("bridge cannot claim builds".into()));
                }
            }
            ServiceRecord::Builder(b) => {
                if hgl_ai_proto::build::builder_inbox(&b.label).as_ref() != Ok(&b.inbox) {
                    return Err(BusError::Nats("invalid power builder".into()));
                }
            }
        }
        for tree in self.recovery.iter().flatten() {
            hgl_ai_proto::build::check_repo(&tree.task.repo)
                .map_err(|_| BusError::Nats("invalid recovery repository".into()))?;
            if !names.contains(&hgl_ai_proto::seat_lock_key(&tree.seat)) || tree.task.issue == 0 {
                return Err(BusError::Nats("invalid power recovery target".into()));
            }
        }

        if self.claims.len() != names.len()
            || names
                .iter()
                .any(|name| !self.claims.iter().any(|c| &c.name == name))
            || self.grace_secs <= 0
            || self
                .claims
                .iter()
                .any(|c| c.record.token.is_empty() || !names.contains(&c.name))
        {
            return Err(BusError::Nats("invalid power claim".into()));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerEvent {
    Heartbeat,
    Sleep,
    Wake,
}

#[derive(Clone)]
pub struct PowerEntry {
    late_renewal: bool,
    pub key: String,
    pub presence: Presence,
    pub revision: u64,
    pub written: i64,
}

/// The write behind a public advertisement. The two buckets have independent
/// revisions. An awake reservation can become presumed asleep without a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "lowercase")]
pub enum PowerObservation {
    Hosts { revision: u64 },
    Power { revision: u64, effective_at: i64 },
}

pub type PowerObservations = std::collections::BTreeMap<String, PowerObservation>;

pub(crate) fn observe_hosts(
    mut observations: Option<&mut PowerObservations>,
) -> impl FnMut(String, u64) {
    move |key, revision| {
        if let Some(obs) = observations.as_deref_mut() {
            obs.insert(key, PowerObservation::Hosts { revision });
        }
    }
}

impl PowerEntry {
    pub fn observation(&self, now: i64) -> PowerObservation {
        // Record the effective transition, not the time another member caused
        // the coordinator to republish the aggregate.
        let presumed = self.presence.power.awake() && !self.effective(now).awake();
        PowerObservation::Power {
            revision: self.revision,
            effective_at: if presumed {
                self.written.saturating_add(HOSTS_TTL.as_secs() as i64)
            } else {
                self.written
            },
        }
    }

    pub fn effective(&self, now: i64) -> Power {
        self.presence.effective(self.written, now)
    }
    pub fn expired(&self, now: i64) -> bool {
        self.late_renewal
            || self
                .effective(now)
                .grace_until()
                .is_some_and(|end| now >= end)
    }
    fn confirmed(&self, now: i64) -> Result<Power> {
        if self.presence.recovery.is_some() || self.presence.released || self.expired(now) {
            Err(BusError::LeaseLost {
                name: self.key.clone(),
            })
        } else {
            Ok(self.effective(now))
        }
    }
}

impl Bus {
    /// A durable reservation also covers an outage longer than HGL_LOCKS' TTL.
    /// Expiry recovery releases the reservation after fencing old deliveries.
    pub(crate) async fn check_reservation(&self, name: &str) -> Result<()> {
        if !(name.starts_with("seat.") || name.starts_with("builder.")) {
            return Ok(());
        }
        if let Some(claim) = self
            .power_entries()
            .await?
            .into_iter()
            .filter(|e| !e.presence.released)
            .flat_map(|e| e.presence.claims)
            .find(|c| c.name == name)
        {
            return Err(BusError::Held {
                name: name.into(),
                holder: claim.record.holder,
                since: claim.record.acquired_at,
            });
        }
        Ok(())
    }

    /// Reconstitute an aged-out acquisition only while its durable reservation
    /// stands in this same locks bucket. Never overwrite a delete or successor.
    async fn wake_claim(&self, claim: &Claim) -> Result<bool> {
        if self.confirm_power_claim(claim).await? {
            return Ok(true);
        }
        let store = self.store(&self.locks, KV_LOCKS).await?;
        if self.locks_identity().await? != claim.identity
            || store
                .entry(&claim.name)
                .await
                .map_err(|e| nats("checking a reserved claim", e))?
                .is_some()
        {
            return Ok(false);
        }
        let value = serde_json::to_vec(&claim.record)
            .map_err(|_| BusError::Nats("encoding reserved lease".into()))?;
        match store.update(&claim.name, value.into(), 0).await {
            Ok(_) => Ok(self.locks_identity().await? == claim.identity),
            Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => {
                self.confirm_power_claim(claim).await
            }
            Err(e) => Err(nats("confirming reserved lease", e)),
        }
    }

    pub async fn power_entries(&self) -> Result<Vec<PowerEntry>> {
        let mut entries = Vec::new();
        let store = self.store(&self.state, KV_STATE).await?;
        for key in kv_read::filtered_keys(self, store, "power.*", |_| true).await? {
            if let Some(e) = self.state_get(&key).await? {
                entries.push(decode(key, e)?);
            }
        }
        Ok(entries)
    }

    pub async fn power_save(&self, key: &str, presence: &Presence, revision: u64) -> Result<u64> {
        if !key.starts_with("power.") {
            return Err(BusError::Nats("invalid power key".into()));
        }
        presence.check()?;
        let json = serde_json::to_string(&Renewal {
            written: None,
            current: presence.clone(),
            previous: None,
        })
        .map_err(|_| BusError::Nats("encoding power record".into()))?;
        self.state_replace(key, &json, revision).await
    }

    /// A caller uses a fresh key per process and the same key on every retry.
    /// Dark-wake heartbeats cannot clear an explicit sleeping mark. The first
    /// heartbeat after an unannounced gap confirms every previous acquisition.
    pub async fn power_event(&self, id: &str, next: Presence, event: PowerEvent) -> Result<Power> {
        // The coordinator can declare this machine a main node from a separate
        // server configuration before a worker using its own config connects.
        let host = match &next.member {
            ServiceRecord::Bridge(h) => h.host.as_str(),
            ServiceRecord::Builder(b) => b.proxy.as_deref().unwrap_or(&b.label),
        };
        Seat::new(host).map_err(|_| BusError::Nats("invalid power host label".into()))?;
        if self.state_exists(&format!("mainnode.{host}")).await? {
            return Err(BusError::LeaseLost {
                name: "main node cannot declare sleep capability".into(),
            });
        }
        let key = format!("power.{id}");
        for _ in 0..APPEND_ATTEMPTS {
            let now = chrono::Utc::now().timestamp();
            let (entry, revision) = self.state_last(&key).await?;
            let mut next = next.clone();
            next.recovery = None;
            next.released = false;
            next.check()?;
            let mut since = now;
            let mut previous = None;
            let mut previous_at = 0;
            if let Some(raw) = entry {
                let old = decode(key.clone(), raw)?;
                let power = old.effective(now);
                if old.presence.recovery.is_some() || old.presence.released || old.expired(now) {
                    return Err(BusError::LeaseLost { name: key });
                }
                if !power.awake() || event == PowerEvent::Wake {
                    if matches!(power, Power::Sleeping { .. }) && event != PowerEvent::Wake {
                        return Ok(power);
                    }
                    if let Power::PresumedAsleep { since: last, .. } = power {
                        since = last;
                    }
                    for claim in &old.presence.claims {
                        if !self.wake_claim(claim).await? {
                            return Err(BusError::LeaseLost {
                                name: claim.name.clone(),
                            });
                        }
                    }
                    if old.expired(chrono::Utc::now().timestamp()) {
                        return Err(BusError::LeaseLost { name: key });
                    }
                }
                previous_at = old.written;
                previous = Some(old.presence);
            } else if revision != 0 || event != PowerEvent::Heartbeat {
                return Err(BusError::LeaseLost { name: key });
            }
            let introduced: Vec<_> = next
                .claims
                .iter()
                .filter(|c| previous.as_ref().is_none_or(|p| !p.claims.contains(c)))
                .cloned()
                .collect();
            for claim in &introduced {
                if self.power_claim(claim).await?.is_none() {
                    return Err(BusError::LeaseLost {
                        name: claim.name.clone(),
                    });
                }
            }
            next.power = match event {
                PowerEvent::Sleep => Power::Sleeping {
                    since,
                    grace_until: since.saturating_add(next.grace_secs),
                },
                PowerEvent::Heartbeat | PowerEvent::Wake => Power::Awake,
            };
            let renewal = Renewal {
                written: None,
                current: next,
                previous: previous.map(|p| (previous_at, p)),
            };
            let json = serde_json::to_string(&renewal)
                .map_err(|_| BusError::Nats("encoding power renewal".into()))?;
            match self.state_replace(&key, &json, revision).await {
                Err(BusError::Conflict { .. }) => continue,
                Ok(saved) => return self.finish_renewal(&key, saved, renewal, &introduced).await,
                Err(e) => return Err(e),
            }
        }
        Err(BusError::Conflict { key, expected: 0 })
    }

    async fn finish_renewal(
        &self,
        key: &str,
        saved: u64,
        renewal: Renewal,
        introduced: &[Claim],
    ) -> Result<Power> {
        // A takeover can complete between the first claim check and the CAS.
        let mut lost = None;
        for claim in introduced {
            if self.power_claim(claim).await?.is_none() {
                lost = Some(&claim.name);
                break;
            }
        }
        // Decode at the broker's commit time before considering a rollback.
        let lost_record = || BusError::LeaseLost { name: key.into() };
        let raw = self.state_get(key).await?.ok_or_else(lost_record)?;
        let committed = decode(key.into(), raw)?;
        let now = chrono::Utc::now().timestamp();
        if let Some(name) = lost {
            let rollback = if let Some(restored) = renewal.rollback(&committed, saved, now)? {
                let value = serde_json::to_string(&restored)
                    .map_err(|_| BusError::Nats("encoding power rollback".into()))?;
                self.state_replace(key, &value, saved).await
            } else {
                self.state_update(key, "", saved).await
            };
            match rollback {
                Ok(_) | Err(BusError::Conflict { .. }) => {
                    return Err(BusError::LeaseLost { name: name.clone() });
                }
                Err(e) => return Err(e),
            }
        }
        committed.confirmed(now)
    }

    /// Keep an acquisition alive through grace. A refresh by its real owner
    /// can race this one; the lease implementation adopts only its own token.
    pub async fn confirm_power_claim(&self, claim: &Claim) -> Result<bool> {
        let Some(mut snap) = self.power_claim(claim).await? else {
            return Ok(false);
        };
        match snap.0.refresh().await {
            Ok(()) => Ok(true),
            Err(BusError::LeaseLost { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub async fn power_claim(&self, claim: &Claim) -> Result<Option<LockSnapshot>> {
        Ok(self.lock_snapshot(&claim.name).await?.filter(|s| {
            s.0.identity == claim.identity
                && s.0.record == claim.record
                && !claim.record.token.is_empty()
        }))
    }

    /// A local seat holding its host lock checks these before touching its worktrees.
    pub async fn power_salvage(
        &self,
        host: &str,
        machine: &str,
        seat: &Seat,
    ) -> Result<Vec<(String, DisplacedTree)>> {
        let mut trees = Vec::new();
        for e in self.power_entries().await? {
            if e.presence.released
                && let ServiceRecord::Bridge(h) = e.presence.member
                && h.host == host
                && h.bridge
                    .is_some_and(|b| b.id.split_once('.').is_some_and(|(id, _)| id == machine))
            {
                trees.extend(
                    e.presence
                        .recovery
                        .into_iter()
                        .flatten()
                        .filter(|t| &t.seat == seat)
                        .map(|t| (e.key.clone(), t)),
                );
            }
        }
        Ok(trees)
    }

    /// Complete the local half of recovery after salvage. Both the registry
    /// delete and the journal update assert the generation they inspected.
    pub async fn power_salvaged(&self, key: &str, tree: &DisplacedTree) -> Result<()> {
        let Some(raw) = self.state_get(key).await? else {
            return Ok(());
        };
        let mut e = decode(key.into(), raw)?;
        let ServiceRecord::Bridge(h) = &e.presence.member else {
            return Err(BusError::Nats("invalid salvage journal".into()));
        };
        let Some(trees) = &mut e.presence.recovery else {
            return Ok(());
        };
        if !e.presence.released || !trees.contains(tree) {
            return Ok(());
        }
        let name = hgl_ai_proto::tree_key(&h.host, &tree.seat, &tree.task, tree.review);
        let store = self.store(&self.trees, KV_TREES).await?;
        if let Some(record) = live_entry(store, &name).await? {
            let current: TreeRecord = serde_json::from_slice(&record.value)
                .map_err(|_| BusError::Nats("invalid tree registry record".into()))?;
            if DisplacedTree::from(&current) == *tree {
                store
                    .purge_expect_revision(&name, Some(record.revision))
                    .await
                    .map_err(|e| nats("retiring salvaged tree", e))?;
            }
        }
        trees.retain(|t| t != tree);
        if trees.is_empty() {
            self.state_update(key, "", e.revision).await?;
        } else {
            self.power_save(key, &e.presence, e.revision).await?;
        }
        Ok(())
    }

    /// Clean exit. An expired incarnation remains until the hub finishes its recovery.
    pub async fn power_exit(&self, id: &str) -> Result<()> {
        let key = format!("power.{id}");
        if let Some(raw) = self.state_get(&key).await? {
            let entry = decode(key.clone(), raw)?;
            if !entry.expired(chrono::Utc::now().timestamp()) && entry.presence.recovery.is_none() {
                self.state_update(&key, "", entry.revision).await?;
            }
        }
        Ok(())
    }
}

/// Store one previous worklist (never nested). A late CAS must remain
/// recoverable even when its sender crashes before reading its acknowledgement.
#[derive(Serialize, Deserialize)]
struct Renewal {
    /// Original broker timestamp when restoring a rejected heartbeat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    written: Option<i64>,
    current: Presence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<(i64, Presence)>,
}

impl Renewal {
    fn rollback(self, committed: &PowerEntry, saved: u64, now: i64) -> Result<Option<Self>> {
        committed.confirmed(now)?;
        if saved != committed.revision {
            return Err(BusError::LeaseLost {
                name: committed.key.clone(),
            });
        }
        // Restoring a rejected renewal is not a heartbeat, even when the old
        // record still said Awake and grace expires before the rollback CAS.
        Ok(self.previous.map(|(written, current)| Self {
            current,
            written: Some(written),
            previous: None,
        }))
    }
}

fn decode(key: String, e: StateEntry) -> Result<PowerEntry> {
    let renewal: Renewal = serde_json::from_str(&e.value)
        .map_err(|_| BusError::Nats("invalid power record".into()))?;
    let mut presence = renewal.current;
    let mut late_renewal = false;
    if let Some((written, mut previous)) = renewal.previous {
        let before = previous.effective(written, e.created);
        if before
            .grace_until()
            .is_some_and(|deadline| e.created >= deadline)
        {
            previous.power = before;
            presence = previous;
            late_renewal = true;
        } else if matches!(presence.power, Power::Sleeping { .. }) {
            let since = match before {
                Power::Sleeping { since, .. } | Power::PresumedAsleep { since, .. } => since,
                Power::Awake => e.created,
            };
            presence.power = Power::Sleeping {
                since,
                grace_until: since.saturating_add(presence.grace_secs),
            };
        }
    }
    presence.check()?;
    Ok(PowerEntry {
        late_renewal,
        key,
        presence,
        revision: e.revision,
        written: renewal.written.unwrap_or(e.created),
    })
}

impl PowerEntry {
    pub fn advertised(&self, now: i64) -> ServiceRecord {
        let mut record = self.presence.member.clone();
        record.redact();
        *record.power_mut() = self.effective(now);
        record
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn presence(host: &str) -> Presence {
        let member = serde_json::from_value(serde_json::json!({
            "host":host, "seats":[], "updated_at":"now","memcap_gb":1,"work_root_free_gb":1
        }))
        .unwrap();
        Presence {
            member: ServiceRecord::Bridge(Box::new(member)),
            claims: vec![],
            jobs: vec![],
            grace_secs: 2700,
            power: Power::Awake,
            released: false,
            recovery: None,
        }
    }

    #[test]
    fn renewal_written_after_grace_keeps_the_previous_worklist_even_if_the_writer_crashes() {
        let mut previous = presence("original");
        previous.power = Power::Sleeping {
            since: 100,
            grace_until: 2800,
        };
        let value = serde_json::to_string(&Renewal {
            written: None,
            current: presence("candidate"),
            previous: Some((100, previous.clone())),
        })
        .unwrap();
        let decode_at = |second| {
            decode(
                "power.test".into(),
                StateEntry {
                    value: value.clone(),
                    revision: 7,
                    created: second,
                    created_nanos: i128::from(second) * 1_000_000_000,
                },
            )
            .unwrap()
        };
        assert_eq!(
            decode_at(2799).presence.member,
            presence("candidate").member
        );
        let late = decode_at(2800);
        assert_eq!(late.presence, previous);
        assert!(
            late.expired(2700),
            "a slow client clock cannot revive this record"
        );
    }

    #[test]
    fn rejected_claim_rollback_preserves_the_old_deadline_and_cannot_undo_recovery() {
        let renewal = || Renewal {
            current: presence("candidate"),
            written: None,
            previous: Some((100, presence("original"))),
        };
        let entry = |r: &Renewal, created| {
            decode(
                "power.test".into(),
                StateEntry {
                    value: serde_json::to_string(r).unwrap(),
                    revision: 8,
                    created,
                    created_nanos: i128::from(created) * 1_000_000_000,
                },
            )
            .unwrap()
        };
        let committed = entry(&renewal(), 240);
        let restored = renewal().rollback(&committed, 8, 241).unwrap().unwrap();
        let after = entry(&restored, 260);
        assert_eq!(
            after.effective(260),
            Power::PresumedAsleep {
                since: 100,
                grace_until: 2800
            }
        );
        assert!(entry(&restored, 2801).expired(2801));
        let lost = |result| assert!(matches!(result, Err(BusError::LeaseLost { .. })));
        lost(renewal().rollback(&entry(&renewal(), 2800), 8, 2800));
        lost(renewal().rollback(&committed, 7, 241));
        let mut recovering = committed;
        recovering.presence.recovery = Some(vec![]);
        lost(renewal().rollback(&recovering, 8, 241));
    }

    #[test]
    fn heartbeat_gap_uses_last_write_and_dark_wake_keeps_original_deadline() {
        let mut p = presence("test");
        assert_eq!(p.effective(100, 219), Power::Awake);
        assert_eq!(
            p.effective(100, 220),
            Power::PresumedAsleep {
                since: 100,
                grace_until: 2800
            }
        );
        p.power = Power::Sleeping {
            since: 120,
            grace_until: 2820,
        };
        assert_eq!(p.effective(150, 6000), p.power);
    }
}
