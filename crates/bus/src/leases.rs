use super::*;

impl Bus {
    /// Take the lease `name` for `holder` if nobody holds it (create-if-absent: of
    /// concurrent callers on any host, one wins). Fails with [`BusError::Held`], naming
    /// the holder, when it is held. The caller refreshes it well within the bucket's
    /// `max_age` and releases it when done.
    pub async fn lock_acquire(&self, name: &str, holder: &str) -> Result<Lease> {
        check_kv_key(name)?;
        let store = self.store(&self.locks, KV_LOCKS).await?;
        let record = LockRecord {
            holder: holder.to_string(),
            acquired_at: utc_now_stamp(),
            token: lease_token(),
        };
        let value: bytes::Bytes = serde_json::to_vec(&record)
            .map_err(|e| nats(&format!("encoding lease {name}"), e))?
            .into();
        match store.create(name, value.clone()).await {
            Ok(revision) => Ok(Lease {
                store: store.clone(),
                name: name.to_string(),
                record,
                value,
                revision,
            }),
            Err(e) if e.kind() == kv::CreateErrorKind::AlreadyExists => {
                let held = live_entry(store, name)
                    .await?
                    .and_then(|e| serde_json::from_slice::<LockRecord>(&e.value).ok());
                Err(BusError::Held {
                    name: name.to_string(),
                    holder: held
                        .as_ref()
                        .map_or_else(|| "another holder".to_string(), |r| r.holder.clone()),
                    since: held.map_or_else(|| "just now".to_string(), |r| r.acquired_at),
                })
            }
            Err(e) => Err(nats(&format!("taking lease {name}"), e)),
        }
    }

    /// Take over the lease `name` from `stale`, a holder the caller knows is dead (a
    /// compare-and-set at the revision it holds, so of concurrent callers one wins). Fails
    /// with [`BusError::Held`] when someone other than `stale` holds it; a lease that went
    /// in the meantime is taken as by [`Bus::lock_acquire`].
    pub async fn lock_take_over(&self, name: &str, holder: &str, stale: &str) -> Result<Lease> {
        check_kv_key(name)?;
        let store = self.store(&self.locks, KV_LOCKS).await?;
        let Some(entry) = live_entry(store, name).await? else {
            return self.lock_acquire(name, holder).await;
        };
        let held = serde_json::from_slice::<LockRecord>(&entry.value).ok();
        let held_by = |r: &Option<LockRecord>| BusError::Held {
            name: name.to_string(),
            holder: r
                .as_ref()
                .map_or_else(|| "another holder".to_string(), |r| r.holder.clone()),
            since: r
                .as_ref()
                .map_or_else(|| "just now".to_string(), |r| r.acquired_at.clone()),
        };
        if held.as_ref().map(|r| r.holder.as_str()) != Some(stale) {
            return Err(held_by(&held));
        }
        let record = LockRecord {
            holder: holder.to_string(),
            acquired_at: utc_now_stamp(),
            token: lease_token(),
        };
        let value: bytes::Bytes = serde_json::to_vec(&record)
            .map_err(|e| nats(&format!("encoding lease {name}"), e))?
            .into();
        match store.update(name, value.clone(), entry.revision).await {
            Ok(revision) => Ok(Lease {
                store: store.clone(),
                name: name.to_string(),
                record,
                value,
                revision,
            }),
            Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => {
                let now = live_entry(store, name)
                    .await?
                    .and_then(|e| serde_json::from_slice::<LockRecord>(&e.value).ok());
                Err(held_by(&now))
            }
            Err(e) => Err(nats(&format!("taking over lease {name}"), e)),
        }
    }

    /// How long a lease in `HGL_LOCKS` lives without a refresh: the bucket's `max_age`.
    pub async fn locks_max_age(&self) -> Result<Duration> {
        let store = self.store(&self.locks, KV_LOCKS).await?;
        let status = store
            .status()
            .await
            .map_err(|e| nats(&format!("reading bucket {KV_LOCKS}"), e))?;
        Ok(status.info.config.max_age)
    }

    /// Who holds the lease `name` now, if anyone.
    pub async fn lock_get(&self, name: &str) -> Result<Option<LockRecord>> {
        check_kv_key(name)?;
        let store = self.store(&self.locks, KV_LOCKS).await?;
        Ok(live_entry(store, name).await?.map(|e| {
            serde_json::from_slice(&e.value).unwrap_or_else(|_| LockRecord {
                holder: "another holder".into(),
                acquired_at: "an unknown time".into(),
                token: String::new(),
            })
        }))
    }

    /// The end of `task` for `seat` recorded in `HGL_ENDED`, if any (within the bucket's
    /// `max_age`).
    pub async fn ended_get(&self, seat: &Seat, task: &TaskKey) -> Result<Option<EndedRecord>> {
        let key = ended_key(seat, task);
        check_kv_key(&key)?;
        let store = self.store(&self.ended, KV_ENDED).await?;
        match live_entry(store, &key).await? {
            Some(e) => serde_json::from_slice(&e.value)
                .map(Some)
                .map_err(|e| nats(&format!("reading ended task {key}"), e)),
            None => Ok(None),
        }
    }

    /// Record in `HGL_ENDED` that `task` ended for `seat` with the note at stream sequence
    /// `seq` (compare-and-set: an end at a later sequence already recorded stands). Returns
    /// the sequence recorded now.
    pub async fn ended_put(&self, seat: &Seat, task: &TaskKey, seq: u64) -> Result<u64> {
        let key = ended_key(seat, task);
        check_kv_key(&key)?;
        let store = self.store(&self.ended, KV_ENDED).await?;
        let record = EndedRecord {
            seq,
            ended_at: utc_now_stamp(),
        };
        let value: bytes::Bytes = serde_json::to_vec(&record)
            .map_err(|e| nats(&format!("encoding ended task {key}"), e))?
            .into();
        for attempt in 0..APPEND_ATTEMPTS {
            let entry = live_entry(store, &key).await?;
            let held = entry
                .as_ref()
                .and_then(|e| serde_json::from_slice::<EndedRecord>(&e.value).ok());
            if let Some(h) = held.filter(|h| h.seq >= seq) {
                return Ok(h.seq);
            }
            let done = match &entry {
                Some(e) => store
                    .update(&key, value.clone(), e.revision)
                    .await
                    .map(drop)
                    .map_err(|e| {
                        (
                            e.kind() == kv::UpdateErrorKind::WrongLastRevision,
                            e.to_string(),
                        )
                    }),
                None => store
                    .create(&key, value.clone())
                    .await
                    .map(drop)
                    .map_err(|e| {
                        (
                            e.kind() == kv::CreateErrorKind::AlreadyExists,
                            e.to_string(),
                        )
                    }),
            };
            match done {
                Ok(()) => return Ok(seq),
                Err((true, _)) => tokio::time::sleep(backoff(attempt)).await,
                Err((false, e)) => return Err(nats(&format!("recording ended task {key}"), e)),
            }
        }
        Err(BusError::Conflict { key, expected: 0 })
    }
}

impl Lease {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn record(&self) -> &LockRecord {
        &self.record
    }

    /// The revision of the lease's last write.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Write the lease again at its revision (compare-and-set), so it lives another
    /// `max_age`. Fails with [`BusError::LeaseLost`] when it expired or was taken.
    ///
    /// Cancellation-safe: a refresh dropped (a caller's timeout) or failed after the hub
    /// committed its write leaves the key a revision ahead of ours. A later refresh that
    /// finds the key moved re-reads it, and when the latest value is still ours (the same
    /// record, token included, which no other lease writes) takes that revision and
    /// writes again; only a value that is not ours, or none, is a lost lease.
    pub async fn refresh(&mut self) -> Result<()> {
        let mut adopted = false;
        loop {
            match self
                .store
                .update(&self.name, self.value.clone(), self.revision)
                .await
            {
                Ok(revision) => {
                    self.revision = revision;
                    return Ok(());
                }
                Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision && !adopted => {
                    // Our own write whose answer we never saw: keep the lease.
                    self.revision = self
                        .own_later_revision()
                        .await?
                        .ok_or_else(|| self.lost())?;
                    adopted = true;
                }
                Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => {
                    return Err(self.lost());
                }
                Err(e) => return Err(nats(&format!("refreshing lease {}", self.name), e)),
            }
        }
    }

    /// The key's latest revision when it is later than ours and still holds our record
    /// (a write of ours whose answer we never saw).
    async fn own_later_revision(&self) -> Result<Option<u64>> {
        let ours = live_entry(&self.store, &self.name).await?.filter(|e| {
            e.revision > self.revision
                && serde_json::from_slice::<LockRecord>(&e.value).ok().as_ref()
                    == Some(&self.record)
        });
        Ok(ours.map(|e| e.revision))
    }

    /// Delete the lease if it is still ours. `false`: it was no longer ours (it expired,
    /// and perhaps another holder took it), so nothing was deleted. Like
    /// [`Lease::refresh`], it takes the later revision of a write of ours whose answer it
    /// never saw, once.
    pub async fn release(self) -> Result<bool> {
        let mut revision = self.revision;
        let mut adopted = false;
        loop {
            match self
                .store
                .purge_expect_revision(&self.name, Some(revision))
                .await
            {
                Ok(()) => return Ok(true),
                Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision && !adopted => {
                    match self.own_later_revision().await? {
                        Some(r) => revision = r,
                        None => return Ok(false),
                    }
                    adopted = true;
                }
                Err(e) if e.kind() == kv::UpdateErrorKind::WrongLastRevision => return Ok(false),
                Err(e) => return Err(nats(&format!("releasing lease {}", self.name), e)),
            }
        }
    }
}
