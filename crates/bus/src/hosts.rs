use super::*;

impl Bus {
    /// Open `HGL_HOSTS` for a write, restoring the memory bucket a hub restart dropped.
    pub(super) async fn hosts_store_for_write(&self) -> Result<&kv::Store> {
        let info = self.api_subject(&format!("STREAM.INFO.KV_{KV_HOSTS}"));
        let absent = self
            .guarded(&info, async {
                match self.js.get_key_value(KV_HOSTS).await {
                    Ok(_) => Ok(false),
                    Err(e) if is_unreachable_kv_open(&e) => Err(BusError::Unreachable {
                        url: self.url.clone(),
                        reason: format!("opening bucket {KV_HOSTS}: {e}"),
                    }),
                    Err(e) if e.to_string().contains(STREAM_NOT_FOUND) => Ok(true),
                    Err(e) => Err(missing(&format!("bucket {KV_HOSTS}"), e)),
                }
            })
            .await?;
        if absent {
            let create = self.api_subject(&format!("STREAM.CREATE.KV_{KV_HOSTS}"));
            let created = self
                .guarded(&create, async {
                    self.js
                        .create_key_value(hosts_config())
                        .await
                        .map(drop)
                        .map_err(|e| nats(&format!("recreating bucket {KV_HOSTS}"), e))
                })
                .await;
            if let Err(create_error) = created {
                // A peer may have recreated it first, or the create reply may have been lost.
                let recovered = self
                    .guarded(&info, async {
                        self.js
                            .get_key_value(KV_HOSTS)
                            .await
                            .map(drop)
                            .map_err(|e| missing(&format!("bucket {KV_HOSTS}"), e))
                    })
                    .await;
                if recovered.is_err() {
                    return Err(create_error);
                }
            }
        }
        self.store(&self.hosts, KV_HOSTS).await
    }

    /// Write this bridge's heartbeat; it expires [`HOSTS_TTL`] after the last write.
    pub async fn host_put(&self, rec: &HostRecord) -> Result<()> {
        if rec.policy.main_node && (rec.policy.can_sleep || !rec.power.awake()) {
            return Err(BusError::Nats(
                "main node cannot declare sleep capability or park work".into(),
            ));
        }
        let store = self.hosts_store_for_write().await?;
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
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        let mut hosts: Vec<HostRecord> =
            list_json_where(self, store, |k| !build::is_builder_key(k)).await?;
        let now = chrono::Utc::now().timestamp();
        for entry in Box::pin(self.power_entries()).await? {
            if entry.presence.released {
                continue;
            }
            if let power::ServiceRecord::Bridge(h) = entry.advertised(now) {
                hosts.push(h);
            }
        }
        for node in Box::pin(self.main_nodes()).await? {
            if node.last_seen().is_none() {
                continue;
            }
            let monitor = node.record();
            if hosts.iter().any(|h| h.host == node.host) {
                for h in hosts.iter_mut().filter(|h| h.host == node.host) {
                    h.policy.main_node = true;
                    h.policy.portable |= monitor.policy.portable;
                }
            } else {
                hosts.push(monitor);
            }
        }
        hosts.sort_by(|a, b| a.host.cmp(&b.host));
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

    /// Deregister a tree by its key ([`TreeRecord::key`]). Deleting a missing key succeeds.
    pub async fn tree_del(&self, key: &str) -> Result<()> {
        check_kv_key(key)?;
        let store = self.store(&self.trees, KV_TREES).await?;
        store
            .purge(key)
            .await
            .map_err(|e| nats(&format!("deleting tree {key}"), e))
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
