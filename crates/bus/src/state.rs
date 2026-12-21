use super::*;
#[cfg(feature = "integration-tests")]
use tokio::sync::oneshot;

#[cfg(feature = "integration-tests")]
pub(super) struct WritePause {
    target: String,
    skip: usize,
    wait: futures::future::BoxFuture<'static, ()>,
}

#[cfg(feature = "integration-tests")]
impl Bus {
    /// Pause one real note publish or state/build CAS after all caller checks, before
    /// submitting it. The two barrier crossings signal arrival and resumption.
    pub fn pause_write_fixture(&self, target: &str, skip: usize) -> Arc<tokio::sync::Barrier> {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let peer = barrier.clone();
        *self.pause.lock().unwrap() = Some(WritePause {
            target: target.to_owned(),
            skip,
            wait: Box::pin(async move {
                peer.wait().await;
                peer.wait().await;
            }),
        });
        barrier
    }

    /// Withhold one successful purge reply. A caller with a maintenance
    /// budget may drop its wait, so releasing the reply must never block.
    pub fn pause_delete_reply_fixture(
        &self,
        key: &str,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (arrived, deleted) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        *self.pause.lock().unwrap() = Some(WritePause {
            target: format!("deleted:{key}"),
            skip: 0,
            wait: Box::pin(async move {
                let _ = arrived.send(());
                let _ = resume.await;
            }),
        });
        (deleted, release)
    }

    pub(super) async fn before_write(&self, target: &str) {
        let wait = {
            let mut pending = self.pause.lock().unwrap();
            let Some(pause) = pending.as_mut().filter(|p| p.target == target) else {
                return;
            };
            if pause.skip > 0 {
                pause.skip -= 1;
                return;
            }
            pending.take().unwrap().wait
        };
        wait.await;
    }
}

#[derive(Clone, Copy)]
enum StateCondition {
    Any,
    Absent,
    Revision(u64),
}

impl Bus {
    /// Latest stored revision matching a subject filter for `fenced_write`.
    /// Callers establish a matching, durable record before taking this snapshot.
    pub async fn state_filter_revision(&self, filter: &str) -> Result<u64> {
        let stream = self
            .js
            .get_stream(format!("KV_{KV_STATE}"))
            .await
            .map_err(|e| missing(KV_STATE, e))?;
        stream
            .get_last_raw_message_by_subject(filter)
            .await
            .map(|m| m.sequence)
            .map_err(|e| nats("reading state fence", e))
    }

    /// Creation time of the current HGL_STATE stream in Unix nanoseconds,
    /// read fresh. A replacement bucket can reuse the same KV revisions.
    pub async fn state_identity(&self) -> Result<i128> {
        let store = self.store(&self.state, KV_STATE).await?;
        leases::stream_identity(store, &self.url).await
    }

    /// Bind runbook CAS to this incarnation, even across a final-check race.
    /// A fresh marker precedes the identity read. The server must still see
    /// that exact marker at the tip AND the expected target revision. Any
    /// intervening traffic can refuse the write. Never replay on another tip.
    pub async fn runbook_cas(
        &self,
        key: &str,
        value: &str,
        revision: u64,
        identity: i128,
    ) -> Result<()> {
        use hgl_ai_proto::runbook;
        if (key != runbook::KEY && runbook::key_revision(key).is_none()) || value.is_empty() {
            return Err(BusError::Nats("invalid runbook write".into()));
        }
        self.fenced_cas("controller.runbook.fence", key, value, revision, identity)
            .await
    }

    /// [`Bus::runbook_cas`] for the review policy and its history (hgl-ai#2526), fenced
    /// on its own marker under `review.policy.>`, which only the runbook's writer writes.
    pub async fn review_policy_cas(
        &self,
        key: &str,
        value: &str,
        revision: u64,
        identity: i128,
    ) -> Result<()> {
        use hgl_ai_proto::review_policy;
        if !review_policy::is_write_key(key) || value.is_empty() {
            return Err(BusError::Nats("invalid review policy write".into()));
        }
        self.fenced_cas(review_policy::FENCE, key, value, revision, identity)
            .await
    }

    pub(crate) async fn fenced_cas(
        &self,
        fence: &str,
        key: &str,
        value: &str,
        revision: u64,
        identity: i128,
    ) -> Result<()> {
        use jetstream::context::PublishErrorKind;
        check_state_key(key)?;
        check_value_size(key, value.len())?;
        if self.state_identity().await? != identity {
            return Err(BusError::Nats("state stream changed before marker".into()));
        }
        let marker = self.kv_subject(KV_STATE, fence);
        let id = lease_token();
        let stamp = Publish::build().message_id(&id).payload("fence".into());
        let ack = self
            .guarded(&marker, async {
                self.js
                    .send_publish(marker.clone(), stamp)
                    .await
                    .map_err(|e| publish_error(&marker, e))?
                    .await
                    .map_err(|e| publish_error(&marker, e))
            })
            .await?;
        if ack.duplicate || self.state_identity().await? != identity {
            return Err(BusError::Nats("state stream changed during marker".into()));
        }
        let subject = self.kv_subject(KV_STATE, key);
        let put = Publish::build()
            .expected_last_message_id(&id)
            .expected_last_sequence(ack.sequence)
            .expected_last_subject_sequence(revision)
            .payload(value.as_bytes().to_vec().into());
        #[cfg(feature = "integration-tests")]
        self.before_write(key).await;
        self.guarded(&subject, async {
            self.js
                .send_publish(subject.clone(), put)
                .await
                .map_err(|e| publish_error(&subject, e))?
                .await
                .map_err(|e| match e.kind() {
                    PublishErrorKind::WrongLastSequence | PublishErrorKind::WrongLastMessageId => {
                        BusError::Conflict {
                            key: key.into(),
                            expected: revision,
                        }
                    }
                    _ => publish_error(&subject, e),
                })?;
            Ok(())
        })
        .await
    }

    /// Whether `key` holds a value, whatever its bytes: not decoded, so a value that is not
    /// UTF-8 still counts. Only a store failure is an error.
    pub async fn state_exists(&self, key: &str) -> Result<bool> {
        check_state_key(key)?;
        let store = self.store(&self.state, KV_STATE).await?;
        Ok(live_entry(store, key).await?.is_some())
    }

    pub async fn state_get(&self, key: &str) -> Result<Option<StateEntry>> {
        check_state_key(key)?;
        let store = self.store(&self.state, KV_STATE).await?;
        match live_entry(store, key).await? {
            Some(e) => Ok(Some(state_entry(key, e)?)),
            None => Ok(None),
        }
    }

    /// `key`'s live value, if any, and the sequence of its newest message, a delete or
    /// purge marker included (0: no message at all): the revision [`Bus::state_replace`]
    /// asserts. Unlike [`Bus::state_get`], a deleted key keeps its revision.
    pub async fn state_last(&self, key: &str) -> Result<(Option<StateEntry>, u64)> {
        let (entry, revision) = self.state_last_entry(key).await?;
        Ok((entry.map(|e| state_entry(key, e)).transpose()?, revision))
    }

    /// Like [`Bus::state_last`], but malformed text can still be replaced
    /// at exactly the revision read. Store errors remain fatal.
    pub async fn state_last_bytes(&self, key: &str) -> Result<(Option<Vec<u8>>, u64)> {
        let (entry, revision) = self.state_last_entry(key).await?;
        if let Some(e) = &entry {
            check_value_size(key, e.value.len())?;
        }
        Ok((entry.map(|e| e.value.to_vec()), revision))
    }

    async fn state_last_entry(&self, key: &str) -> Result<(Option<kv::Entry>, u64)> {
        check_state_key(key)?;
        let store = self.store(&self.state, KV_STATE).await?;
        let entry = store
            .entry(key)
            .await
            .map_err(|e| nats(&format!("reading {key}"), e))?;
        let revision = entry.as_ref().map_or(0, |e| e.revision);
        Ok((
            entry.filter(|e| e.operation == kv::Operation::Put),
            revision,
        ))
    }

    async fn write_state(
        &self,
        key: &str,
        value: &str,
        condition: StateCondition,
        write: impl Future<Output = Result<u64>>,
    ) -> Result<u64> {
        if key != hgl_ai_proto::capacity::KEY {
            return self.guarded(&self.kv_subject(KV_STATE, key), write).await;
        }
        Box::pin(self.admission_write(KV_STATE, |commit| async move {
            // The bucket predecessor covers every change since this read,
            // including deletion or a new dispatch after lease loss.
            if !matches!(condition, StateCondition::Any) {
                let (entry, revision) = self.state_last_entry(key).await?;
                match condition {
                    StateCondition::Absent if entry.is_some() => {
                        return Err(BusError::Conflict {
                            key: key.into(),
                            expected: 0,
                        });
                    }
                    StateCondition::Revision(expected) if revision != expected => {
                        return Err(BusError::Conflict {
                            key: key.into(),
                            expected,
                        });
                    }
                    _ => {}
                }
            }
            let revision = commit.write(self, key, value.as_bytes()).await?;
            Ok(if value.is_empty() { 0 } else { revision })
        }))
        .await
    }

    /// Publish a capacity observation if its policy check succeeds. Recheck
    /// after taking the state predecessor, including on retries, so a policy
    /// change after the read can fence the write.
    pub async fn publish_capacity_if(
        &self,
        value: &str,
        allowed: impl AsyncFn() -> Result<bool>,
    ) -> Result<bool> {
        let key = hgl_ai_proto::capacity::KEY;
        check_value_size(key, value.len())?;
        Box::pin(self.admission_write(KV_STATE, |commit| async {
            if !allowed().await? {
                return Ok(false);
            }
            commit.write(self, key, value.as_bytes()).await?;
            Ok(true)
        }))
        .await
    }

    /// Write `value` to `key` only if the newest message of the key is still `revision`
    /// ([`Bus::state_last`]): a delete marker is a message, and `0` means none at all. A
    /// strict compare-and-set: unlike [`Bus::state_update`] at 0, nothing is read again,
    /// so a write made after `revision` was read always conflicts. Returns the new revision.
    pub async fn state_replace(&self, key: &str, value: &str, revision: u64) -> Result<u64> {
        check_state_key(key)?;
        if value.is_empty() {
            return Err(BusError::Nats(format!(
                "state {key}: an empty value deletes; nothing to replace it with"
            )));
        }
        check_value_size(key, value.len())?;
        let store = self.store(&self.state, KV_STATE).await?;
        #[cfg(feature = "integration-tests")]
        self.before_write(key).await;
        self.write_state(key, value, StateCondition::Revision(revision), async {
            store
                .update(key, value.as_bytes().to_vec().into(), revision)
                .await
                .map_err(|e| match e.kind() {
                    kv::UpdateErrorKind::WrongLastRevision => BusError::Conflict {
                        key: key.to_string(),
                        expected: revision,
                    },
                    _ => nats(&format!("writing state {key}"), e),
                })
        })
        .await
    }

    /// Put `value` whatever the key holds; an empty value deletes the key (§8).
    /// Returns the new revision (0 on delete). A blind write: writers of shared
    /// keys use [`Bus::state_create`], [`Bus::state_update`] or [`Bus::append_line`].
    pub async fn state_put(&self, key: &str, value: &str) -> Result<u64> {
        if value.is_empty() {
            self.state_del(key).await?;
            return Ok(0);
        }
        check_state_key(key)?;
        check_value_size(key, value.len())?;
        let store = self.store(&self.state, KV_STATE).await?;
        self.write_state(key, value, StateCondition::Any, async {
            store
                .put(key, value.as_bytes().to_vec().into())
                .await
                .map_err(|e| nats(&format!("writing state {key}"), e))
        })
        .await
    }

    /// Create `key` only if it is absent (a deleted key counts as absent).
    /// Fails with [`BusError::Conflict`] (`expected: 0`) when it exists.
    pub async fn state_create(&self, key: &str, value: &str) -> Result<u64> {
        check_state_key(key)?;
        if value.is_empty() {
            return Err(BusError::Nats(format!(
                "state {key}: an empty value deletes; nothing to create"
            )));
        }
        check_value_size(key, value.len())?;
        let store = self.store(&self.state, KV_STATE).await?;
        self.write_state(key, value, StateCondition::Absent, async {
            store
                .create(key, value.as_bytes().to_vec().into())
                .await
                .map_err(|e| match e.kind() {
                    kv::CreateErrorKind::AlreadyExists => BusError::Conflict {
                        key: key.to_string(),
                        expected: 0,
                    },
                    _ => nats(&format!("creating state {key}"), e),
                })
        })
        .await
    }

    /// Replace `key` only if it is still at `expected_revision` (compare-and-set);
    /// `expected_revision == 0` means "only if absent" ([`Bus::state_create`]).
    /// An empty value deletes, under the same condition, and returns 0.
    /// Fails with [`BusError::Conflict`] when another writer got there first.
    pub async fn state_update(
        &self,
        key: &str,
        value: &str,
        expected_revision: u64,
    ) -> Result<u64> {
        if expected_revision == 0 {
            return self.state_create(key, value).await;
        }
        check_state_key(key)?;
        check_value_size(key, value.len())?;
        let store = self.store(&self.state, KV_STATE).await?;
        #[cfg(feature = "integration-tests")]
        self.before_write(key).await;
        let conflict = |e: kv::UpdateError| match e.kind() {
            kv::UpdateErrorKind::WrongLastRevision => BusError::Conflict {
                key: key.to_string(),
                expected: expected_revision,
            },
            _ => nats(&format!("writing state {key}"), e),
        };
        self.write_state(
            key,
            value,
            StateCondition::Revision(expected_revision),
            async {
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
            },
        )
        .await
    }

    /// Append `line` and a newline to `key` (creating it if absent), retrying
    /// the compare-and-set until it wins, as `landed.log` needs. A trailing
    /// newline of `line` is dropped; the old value gets one if it lacks it.
    /// Returns the new revision.
    pub async fn append_line(&self, key: &str, line: &str) -> Result<u64> {
        self.append_line_inner(key, line, false).await
    }

    /// Append `line` unless that exact line is already present. Retrying a committed append
    /// whose response was lost is therefore a successful no-op.
    pub async fn append_line_once(&self, key: &str, line: &str) -> Result<u64> {
        self.append_line_inner(key, line, true).await
    }

    async fn append_line_inner(&self, key: &str, line: &str, once: bool) -> Result<u64> {
        let line = line.strip_suffix('\n').unwrap_or(line);
        for attempt in 0..APPEND_ATTEMPTS {
            let res = match self.state_get(key).await? {
                None => self.state_create(key, &format!("{line}\n")).await,
                Some(e) => {
                    if once && e.value.lines().any(|existing| existing == line) {
                        return Ok(e.revision);
                    }
                    let mut value = e.value;
                    if !value.is_empty() && !value.ends_with('\n') {
                        value.push('\n');
                    }
                    value.push_str(line);
                    value.push('\n');
                    self.state_update(key, &value, e.revision).await
                }
            };
            match res {
                Err(BusError::Conflict { .. }) => tokio::time::sleep(backoff(attempt)).await,
                other => return other,
            }
        }
        Err(BusError::Conflict {
            key: key.to_string(),
            expected: 0,
        })
    }

    /// Delete a key and its history. Deleting a missing key succeeds.
    pub async fn state_del(&self, key: &str) -> Result<()> {
        check_state_key(key)?;
        let store = self.store(&self.state, KV_STATE).await?;
        self.write_state(key, "", StateCondition::Any, async {
            store
                .purge(key)
                .await
                .map(|()| 0)
                .map_err(|e| nats(&format!("deleting state {key}"), e))
        })
        .await
        .map(drop)
    }

    /// Each later write, delete or purge of an `HGL_STATE` key matching one of `keys`
    /// (a trailing `.>` matches a prefix), from now on.
    pub async fn state_watch(&self, keys: &[&str]) -> Result<StateWatch> {
        for key in keys {
            check_state_key(key.trim_end_matches(".>"))?;
        }
        let store = self.store(&self.state, KV_STATE).await?;
        let watch = store
            .watch_many(keys.iter().copied())
            .await
            .map_err(|e| nats("watching state", e))?;
        Ok(StateWatch(watch))
    }

    /// The live keys of `HGL_STATE` that start with `prefix`, sorted.
    pub async fn state_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let store = self.store(&self.state, KV_STATE).await?;
        keys(self, store, |key| key.starts_with(prefix)).await
    }
}

/// A live `HGL_STATE` entry, decoded.
fn state_entry(key: &str, e: kv::Entry) -> Result<StateEntry> {
    check_value_size(key, e.value.len())?;
    let value = String::from_utf8(e.value.to_vec()).map_err(|_| BusError::Undecodable {
        key: key.to_string(),
    })?;
    Ok(StateEntry {
        value,
        revision: e.revision,
        created: e.created.unix_timestamp(),
        created_nanos: e.created.unix_timestamp_nanos(),
    })
}

/// Changes to watched `HGL_STATE` keys ([`Bus::state_watch`]).
pub struct StateWatch(kv::Watch);

impl StateWatch {
    /// The next changed key; `None` when the watch ended.
    pub async fn next(&mut self) -> Option<Result<String>> {
        self.0.next().await.map(|change| {
            change
                .map(|entry| entry.key)
                .map_err(|e| nats("watching state", e))
        })
    }
}
