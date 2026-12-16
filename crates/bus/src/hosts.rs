use super::*;

const BRIDGE_SEEN_PREFIX: &str = "bridge-seen.";

pub(crate) fn bridge_seen_key(host: &str) -> String {
    format!("{BRIDGE_SEEN_PREFIX}{host}")
}

/// One exact `HGL_TREES` record and the KV revision observed for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub record: TreeRecord,
    pub revision: u64,
}

impl Bus {
    /// Remember the latest successful heartbeat for display after live presence expires.
    /// A delayed write from the outgoing slot cannot move this time backward.
    pub async fn remember_bridge_seen(&self, host: &str, stamp: &str) -> Result<()> {
        Seat::new(host)?;
        if hgl_ai_proto::parse_stamp(stamp).is_none() {
            return Err(BusError::Nats("invalid bridge heartbeat time".into()));
        }
        let key = bridge_seen_key(host);
        for _ in 0..APPEND_ATTEMPTS {
            let (seen, revision) = self.state_last(&key).await?;
            if seen.as_ref().is_some_and(|entry| {
                hgl_ai_proto::parse_stamp(&entry.value).is_some() && entry.value.as_str() >= stamp
            }) {
                return Ok(());
            }
            match self.state_replace(&key, stamp, revision).await {
                Ok(_) => return Ok(()),
                Err(BusError::Conflict { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(BusError::Conflict { key, expected: 0 })
    }

    /// Last sightings for bridge status. Routing continues to use only `hosts()`.
    pub async fn bridge_sightings(&self) -> Result<std::collections::BTreeMap<String, String>> {
        let mut sightings = std::collections::BTreeMap::new();
        let store = self.store(&self.state, KV_STATE).await?;
        let filter = format!("{BRIDGE_SEEN_PREFIX}*");
        for key in kv_read::filtered_keys(self, store, &filter, |_| true).await? {
            let host = &key[BRIDGE_SEEN_PREFIX.len()..];
            if Seat::new(host).is_ok()
                && let Some(entry) = self.state_get(&key).await?
                && hgl_ai_proto::parse_stamp(&entry.value).is_some()
            {
                sightings.insert(host.to_owned(), entry.value);
            }
        }
        Ok(sightings)
    }

    /// Write this bridge's heartbeat; it expires [`HOSTS_TTL`] after the last write.
    pub async fn host_put(&self, rec: &HostRecord) -> Result<()> {
        if rec.policy.main_node && (rec.policy.can_sleep || !rec.power.awake()) {
            return Err(BusError::Nats(
                "main node cannot declare sleep capability or park work".into(),
            ));
        }
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        put_json(store, &rec.key(), rec).await
    }

    /// Remove a host record before it expires (a bridge shutting down).
    pub async fn host_del(&self, key: &str) -> Result<()> {
        check_kv_key(key)?;
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        store
            .purge(key)
            .await
            .map_err(|e| nats(&format!("deleting host record {key}"), e))
    }

    /// Remove the heartbeat observed by a peer only while it is still that write.
    pub async fn host_del_if_unchanged(&self, observed: &HostRecord) -> Result<()> {
        let key = observed.key();
        check_kv_key(&key)?;
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        let Some(entry) = live_entry(store, &key).await? else {
            return Ok(());
        };
        if serde_json::from_slice::<HostRecord>(&entry.value)
            .ok()
            .as_ref()
            != Some(observed)
        {
            return Ok(());
        }
        match store
            .purge_expect_revision(&key, Some(entry.revision))
            .await
        {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => Ok(()),
            Err(e) => Err(nats("retiring a stale bridge heartbeat", e)),
        }
    }

    /// Every live host record, ordered by host label (builder records are apart:
    /// [`Bus::builders`]).
    pub async fn hosts(&self) -> Result<Vec<HostRecord>> {
        Ok(self
            .observed_hosts(chrono::Utc::now().timestamp())
            .await?
            .into_iter()
            .map(|(h, _)| h)
            .collect())
    }

    /// Pair each host with its source observation. A standalone main node
    /// monitor has no heartbeat in either source.
    pub async fn observed_hosts(
        &self,
        now: i64,
    ) -> Result<Vec<(HostRecord, Option<power::PowerObservation>)>> {
        self.read_hosts(now, false).await
    }

    /// Read presence for a dispatch decision, failing if a bridge record is unreadable.
    pub async fn dispatch_hosts(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<HostRecord>> {
        Ok(self
            .read_hosts(now.timestamp(), true)
            .await?
            .into_iter()
            .map(|(h, _)| h)
            .collect())
    }

    async fn read_hosts(
        &self,
        now: i64,
        strict: bool,
    ) -> Result<Vec<(HostRecord, Option<power::PowerObservation>)>> {
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        let is_host = |key: &str| !build::is_builder_key(key);
        let mut hosts: Vec<(HostRecord, _)> = if strict {
            list_json_strict_where(self, store, is_host)
                .await?
                .into_iter()
                .map(|h| (h, None))
                .collect()
        } else {
            list_json_where(self, store, is_host, |h, revision| {
                (h, Some(power::PowerObservation::Hosts { revision }))
            })
            .await?
        };
        for entry in Box::pin(self.power_entries()).await? {
            if entry.presence.released {
                continue;
            }
            if let power::ServiceRecord::Bridge(h) = entry.advertised(now) {
                hosts.push((*h, Some(entry.observation(now))));
            }
        }
        for node in Box::pin(self.main_nodes()).await? {
            if node.last_seen().is_none() {
                continue;
            }
            let monitor = node.record();
            if hosts.iter().any(|(h, _)| h.host == node.host) {
                for (h, _) in hosts.iter_mut().filter(|(h, _)| h.host == node.host) {
                    h.policy.main_node = true;
                    h.policy.portable |= monitor.policy.portable;
                }
            } else {
                hosts.push((monitor, None));
            }
        }
        hosts.sort_by(|(a, _), (b, _)| a.host.cmp(&b.host));
        Ok(hosts)
    }

    /// The live host whose bridge serves `seat`, if any. A seat is served by a
    /// bridge or interactively, never both (PROTO-6).
    pub async fn bridge_host(&self, seat: &Seat) -> Result<Option<String>> {
        Ok(self
            .hosts()
            .await?
            .into_iter()
            .filter(|h| {
                h.power
                    .grace_until()
                    .is_none_or(|end| chrono::Utc::now().timestamp() < end)
            })
            .find(|h| h.seats.iter().any(|s| &s.seat == seat))
            .map(|h| h.host))
    }

    async fn tree_value(&self, key: &str) -> Result<Option<kv::Entry>> {
        check_kv_key(key)?;
        let store = self.store(&self.trees, KV_TREES).await?;
        live_entry(store, key).await
    }

    /// A turn can replace malformed local data from its task file. A failed
    /// read must still defer the turn to preserve a registry-only completion.
    pub async fn tree_for_republish(&self, key: &str) -> Result<Option<TreeRecord>> {
        let Some(entry) = self.tree_value(key).await? else {
            return Ok(None);
        };
        match serde_json::from_slice(&entry.value) {
            Ok(record) => Ok(Some(record)),
            Err(e) => {
                tracing::warn!(key, "skipping an unreadable tree before republishing: {e}");
                Ok(None)
            }
        }
    }

    /// Read and decode one exact `HGL_TREES` key, without scanning other records.
    pub async fn tree_entry(&self, key: &str) -> Result<Option<TreeEntry>> {
        let Some(entry) = self.tree_value(key).await? else {
            return Ok(None);
        };
        let record = serde_json::from_slice(&entry.value)
            .map_err(|error| BusError::Nats(format!("{key} is unreadable: {error}")))?;
        Ok(Some(TreeEntry {
            record,
            revision: entry.revision,
        }))
    }

    /// Write `HGL_TREES/<TreeRecord::key()>` (PROTO-13).
    pub async fn tree_put(&self, rec: &TreeRecord) -> Result<()> {
        let store = self.store(&self.trees, KV_TREES).await?;
        put_json(store, &rec.key(), rec).await
    }

    /// Register `rec` without losing a fresher record a concurrent writer put under its key
    /// (hgl-ai#51): a compare-and-set of `rec` merged with the record held
    /// ([`TreeRecord::merge_held`]), retried on a lost race. Returns the record now held.
    pub async fn tree_merge(&self, rec: &TreeRecord) -> Result<TreeRecord> {
        let key = rec.key();
        check_kv_key(&key)?;
        let store = self.store(&self.trees, KV_TREES).await?;
        for attempt in 0..APPEND_ATTEMPTS {
            let entry = live_entry(store, &key).await?;
            let held = entry
                .as_ref()
                .and_then(|e| serde_json::from_slice::<TreeRecord>(&e.value).ok());
            let mut merged = rec.clone();
            if let Some(h) = &held {
                merged.merge_held(h);
                if &merged == h {
                    return Ok(merged);
                }
            }
            let value: bytes::Bytes = serde_json::to_vec(&merged)
                .map_err(|e| nats(&format!("encoding tree {key}"), e))?
                .into();
            let done = match &entry {
                Some(e) => store
                    .update(&key, value, e.revision)
                    .await
                    .map(drop)
                    .map_err(|e| {
                        (
                            e.kind() == kv::UpdateErrorKind::WrongLastRevision,
                            e.to_string(),
                        )
                    }),
                None => store.create(&key, value).await.map(drop).map_err(|e| {
                    (
                        e.kind() == kv::CreateErrorKind::AlreadyExists,
                        e.to_string(),
                    )
                }),
            };
            match done {
                Ok(()) => return Ok(merged),
                Err((true, _)) => tokio::time::sleep(backoff(attempt)).await,
                Err((false, e)) => return Err(nats(&format!("writing tree {key}"), e)),
            }
        }
        Err(BusError::Conflict { key, expected: 0 })
    }

    /// Finish the previous host's registration after handover. Only update
    /// the observed generation, never recreate a deleted key.
    pub async fn repair_tree_assignment(&self, observed: &TreeRecord, seq: u64) -> Result<()> {
        let key = observed.key();
        let Some(mut entry) = self.tree_entry(&key).await? else {
            return Ok(());
        };
        let rec = &mut entry.record;
        if rec.key() != key
            || rec.seq != observed.seq
            || rec.created_at != observed.created_at
            || rec.assign_done_seq >= Some(seq)
        {
            return Ok(());
        }
        rec.assign_done_seq = Some(seq);
        let value = serde_json::to_vec(rec).map_err(|e| nats("encoding assignment repair", e))?;
        self.store(&self.trees, KV_TREES)
            .await?
            .update(&key, value.into(), entry.revision)
            .await
            .map(drop)
            .map_err(|e| nats(&format!("repairing assignment in {key}"), e))
    }

    /// Deregister a tree by its key ([`TreeRecord::key`]). Deleting a missing key succeeds.
    pub async fn tree_del(&self, key: &str) -> Result<()> {
        check_kv_key(key)?;
        let store = self.store(&self.trees, KV_TREES).await?;
        store
            .purge(key)
            .await
            .map_err(|e| nats(&format!("deleting tree {key}"), e))
    }

    /// Deregister `key` only while it remains at the exact revision observed. Any
    /// replacement, even one with the same generation fields, is a conflict and is kept.
    pub async fn tree_del_at(&self, key: &str, revision: u64) -> Result<()> {
        check_kv_key(key)?;
        let store = self.store(&self.trees, KV_TREES).await?;
        match store.purge_expect_revision(key, Some(revision)).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => {
                Err(BusError::Conflict {
                    key: key.into(),
                    expected: revision,
                })
            }
            Err(e) => Err(nats(&format!("deleting tree {key}"), e)),
        }
    }

    /// Deregister `rec`'s tree only while the record held under its key is that tree's (the
    /// same `created_at` and `seq`): a tree made anew at the key since keeps its record
    /// (hgl-ai#538). A compare-and-delete, retried when a merge of the same tree raced it.
    /// Deleting a missing key succeeds.
    pub async fn tree_del_of(&self, rec: &TreeRecord) -> Result<()> {
        let key = rec.key();
        check_kv_key(&key)?;
        let store = self.store(&self.trees, KV_TREES).await?;
        for attempt in 0..APPEND_ATTEMPTS {
            let Some(entry) = live_entry(store, &key).await? else {
                return Ok(());
            };
            let held = serde_json::from_slice::<TreeRecord>(&entry.value).ok();
            if held.is_none_or(|h| (&h.created_at, h.seq) != (&rec.created_at, rec.seq)) {
                return Ok(());
            }
            match store
                .purge_expect_revision(&key, Some(entry.revision))
                .await
            {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => {
                    tokio::time::sleep(backoff(attempt)).await
                }
                Err(e) => return Err(nats(&format!("deleting tree {key}"), e)),
            }
        }
        Err(BusError::Conflict { key, expected: 0 })
    }

    /// Every registered tree, ordered by key.
    pub async fn trees(&self) -> Result<Vec<TreeRecord>> {
        let store = self.store(&self.trees, KV_TREES).await?;
        list_json(self, store).await
    }

    /// Every registered tree. An unreadable record makes the whole read fail.
    pub async fn trees_strict(&self) -> Result<Vec<TreeRecord>> {
        let store = self.store(&self.trees, KV_TREES).await?;
        list_json_strict(self, store).await
    }
}

/// `HGL_TREES` access (PROTO-13); implemented for the hub connection.
pub trait Registry: Send + Sync {
    fn tree_put(&self, rec: &TreeRecord) -> impl Future<Output = crate::Result<()>> + Send;
    /// Put `rec` merged with the record held, never losing a fresher one (hgl-ai#51).
    fn tree_merge(
        &self,
        rec: &TreeRecord,
    ) -> impl Future<Output = crate::Result<TreeRecord>> + Send;
    fn tree_del(&self, key: &str) -> impl Future<Output = crate::Result<()>> + Send;
    /// Delete `rec`'s record only while the one held is that tree's (hgl-ai#538).
    fn tree_del_of(&self, rec: &TreeRecord) -> impl Future<Output = crate::Result<()>> + Send;
    fn trees(&self) -> impl Future<Output = crate::Result<Vec<TreeRecord>>> + Send;
}

impl Registry for crate::Bus {
    async fn tree_put(&self, rec: &TreeRecord) -> crate::Result<()> {
        crate::Bus::tree_put(self, rec).await
    }
    async fn tree_merge(&self, rec: &TreeRecord) -> crate::Result<TreeRecord> {
        crate::Bus::tree_merge(self, rec).await
    }
    async fn tree_del(&self, key: &str) -> crate::Result<()> {
        crate::Bus::tree_del(self, key).await
    }
    async fn tree_del_of(&self, rec: &TreeRecord) -> crate::Result<()> {
        crate::Bus::tree_del_of(self, rec).await
    }
    async fn trees(&self) -> crate::Result<Vec<TreeRecord>> {
        crate::Bus::trees(self).await
    }
}
