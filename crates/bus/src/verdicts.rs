use super::*;

impl Bus {
    /// Detect writes, removals and bucket replacements during the last
    /// landing lease refresh. A changed position requires checking the
    /// specific records again, since unrelated work shares these buckets.
    pub async fn landing_evidence_position(&self) -> Result<[(i128, u64, u64); 6]> {
        let build = self
            .store(&self.build, hgl_ai_proto::build::KV_BUILD)
            .await?;
        let verdicts = self.store(&self.verdicts, KV_VERDICTS).await?;
        let state = self.store(&self.state, KV_STATE).await?;
        let trees = self.store(&self.trees, KV_TREES).await?;
        let hosts = self.store(&self.hosts, KV_HOSTS).await?;
        // Opening a scoped owner question need not publish a Note.
        let threads = self.store(&self.threads, KV_THREADS).await?;
        let (build, verdicts, state, trees, hosts, threads) = tokio::try_join!(
            leases::stream_state_with_messages(build, &self.url),
            leases::stream_state_with_messages(verdicts, &self.url),
            leases::stream_state_with_messages(state, &self.url),
            leases::stream_state_with_messages(trees, &self.url),
            leases::stream_state_with_messages(hosts, &self.url),
            leases::stream_state_with_messages(threads, &self.url),
        )?;
        Ok([build, verdicts, state, trees, hosts, threads])
    }

    /// Revision numbers in a protected build proof are local to these three streams.
    pub async fn build_evidence_identities(&self) -> Result<[i128; 3]> {
        let build = self
            .store(&self.build, hgl_ai_proto::build::KV_BUILD)
            .await?;
        let verdicts = self.store(&self.verdicts, KV_VERDICTS).await?;
        Ok([
            leases::stream_identity(build, &self.url).await?,
            leases::stream_identity(verdicts, &self.url).await?,
            self.state_identity().await?,
        ])
    }

    pub async fn verdict_get(&self, key: &str) -> Result<Option<StateEntry>> {
        check_state_key(key)?;
        let store = self.store(&self.verdicts, KV_VERDICTS).await?;
        match live_entry(store, key).await? {
            Some(e) => {
                check_value_size(key, e.value.len())?;
                let value = String::from_utf8(e.value.to_vec())
                    .map_err(|_| BusError::Nats(format!("verdict {key} is not UTF-8")))?;
                Ok(Some(StateEntry {
                    value,
                    revision: e.revision,
                    created: e.created.unix_timestamp(),
                    created_nanos: e.created.unix_timestamp_nanos(),
                }))
            }
            None => Ok(None),
        }
    }

    /// Put `value` whatever the key holds; an empty value deletes the key (§8).
    /// Returns the new revision (0 on delete). A blind write: writers of shared
    /// keys use [`Bus::verdict_create`] or [`Bus::verdict_update`].
    pub async fn verdict_put(&self, key: &str, value: &str) -> Result<u64> {
        if value.is_empty() {
            self.verdict_del(key).await?;
            return Ok(0);
        }
        check_state_key(key)?;
        check_value_size(key, value.len())?;
        let store = self.store(&self.verdicts, KV_VERDICTS).await?;
        self.guarded(&self.kv_subject(KV_VERDICTS, key), async {
            store
                .put(key, value.as_bytes().to_vec().into())
                .await
                .map_err(|e| nats(&format!("writing verdict {key}"), e))
        })
        .await
    }

    /// Create `key` only if it is absent (a deleted key counts as absent).
    /// Fails with [`BusError::Conflict`] (`expected: 0`) when it exists.
    pub async fn verdict_create(&self, key: &str, value: &str) -> Result<u64> {
        check_state_key(key)?;
        if value.is_empty() {
            return Err(BusError::Nats(format!(
                "verdict {key}: an empty value deletes; nothing to create"
            )));
        }
        check_value_size(key, value.len())?;
        let store = self.store(&self.verdicts, KV_VERDICTS).await?;
        self.guarded(&self.kv_subject(KV_VERDICTS, key), async {
            store
                .create(key, value.as_bytes().to_vec().into())
                .await
                .map_err(|e| match e.kind() {
                    kv::CreateErrorKind::AlreadyExists => BusError::Conflict {
                        key: key.to_string(),
                        expected: 0,
                    },
                    _ => nats(&format!("creating verdict {key}"), e),
                })
        })
        .await
    }

    /// Replace `key` only if it is still at `expected_revision` (compare-and-set);
    /// `expected_revision == 0` means "only if absent" ([`Bus::verdict_create`]).
    /// An empty value deletes, under the same condition, and returns 0.
    /// Fails with [`BusError::Conflict`] when another writer got there first.
    pub async fn verdict_update(
        &self,
        key: &str,
        value: &str,
        expected_revision: u64,
    ) -> Result<u64> {
        if expected_revision == 0 {
            return self.verdict_create(key, value).await;
        }
        check_state_key(key)?;
        check_value_size(key, value.len())?;
        let store = self.store(&self.verdicts, KV_VERDICTS).await?;
        let conflict = |e: kv::UpdateError| match e.kind() {
            kv::UpdateErrorKind::WrongLastRevision => BusError::Conflict {
                key: key.to_string(),
                expected: expected_revision,
            },
            _ => nats(&format!("writing verdict {key}"), e),
        };
        self.guarded(&self.kv_subject(KV_VERDICTS, key), async {
            if value.is_empty() {
                store
                    .purge_expect_revision(key, Some(expected_revision))
                    .await
                    .map_err(conflict)?;
                return Ok(0);
            }
            store
                .update(key, value.as_bytes().to_vec().into(), expected_revision)
                .await
                .map_err(conflict)
        })
        .await
    }

    pub async fn verdict_del(&self, key: &str) -> Result<()> {
        check_state_key(key)?;
        let store = self.store(&self.verdicts, KV_VERDICTS).await?;
        self.guarded(&self.kv_subject(KV_VERDICTS, key), async {
            store
                .purge(key)
                .await
                .map_err(|e| nats(&format!("deleting verdict {key}"), e))
        })
        .await
    }

    /// The live keys of `HGL_VERDICTS` that start with `prefix`, sorted.
    pub async fn verdict_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let store = self.store(&self.verdicts, KV_VERDICTS).await?;
        if let Some(parent) = prefix.strip_suffix('.')
            && check_kv_key(parent).is_ok()
        {
            return kv_read::filtered_keys(self, store, &format!("{parent}.>"), |_| true).await;
        }
        keys(self, store, |key| key.starts_with(prefix)).await
    }
}
