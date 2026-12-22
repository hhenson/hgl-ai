//! Fence the v2 remote owner before reclaiming interrupted work.
use super::*;

pub(super) async fn replace(h: &dyn Hub, name: &str, v: Value) -> Result<u64> {
    loop {
        let wrote = match h.doc_get(name).await? {
            Some(d) => h.doc_update(name, v.clone(), d.revision).await,
            None => h.doc_create(name, v.clone()).await,
        };
        match wrote {
            Ok(rev) => return Ok(rev.0),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// The ended builds whose checkout an unproven command may still write. Each one's record
/// keeps `taking_tree`, so a restart finds it again.
#[derive(Default)]
pub(super) struct Kept {
    builds: Mutex<BTreeSet<String>>,
    added: tokio::sync::Notify,
}

impl Kept {
    pub(super) fn add(&self, id: &str) {
        self.builds.lock().unwrap().insert(id.into());
        self.added.notify_one();
    }
}

impl Worker {
    pub(super) async fn free_owned(&self, id: &str) -> Result<bool> {
        let lane = self.lane.clone();
        let user = id.to_owned();
        tokio::task::spawn_blocking(move || lane.free_owned(&user)).await?
    }

    /// Try again to free the kept checkouts. One that is not free stays for the next try.
    pub(super) async fn free_kept(&self, h: &dyn Hub) {
        let builds = std::mem::take(&mut *self.kept.builds.lock().unwrap());
        for id in builds {
            match self.free_kept_build(h, &id).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => tracing::warn!(%id, %error, "cannot free a kept checkout"),
            }
            self.kept.add(&id);
        }
    }

    async fn free_kept_build(&self, h: &dyn Hub, id: &str) -> Result<bool> {
        if !self.free_owned(id).await? {
            return Ok(false);
        }
        loop {
            let mut d = get(h, id).await?;
            if d.value
                .as_object_mut()
                .is_none_or(|r| r.remove("taking_tree").is_none())
            {
                return Ok(true);
            }
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => return Ok(true),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    async fn kept_due(&self, h: &dyn Hub) {
        self.kept.added.notified().await;
        let clock = h.clock();
        clock
            .until(clock.now() + chrono::Duration::seconds(30))
            .await;
    }

    pub(super) async fn retry_due(&self, h: &dyn Hub) {
        self.retry_landing.notified().await;
        let clock = h.clock();
        clock
            .until(clock.now() + chrono::Duration::seconds(30))
            .await;
    }

    pub async fn shutdown_remote(&self) {
        self.lane.disconnect().await;
    }
    pub async fn start(&self, h: Bus) -> Result<tokio::task::JoinHandle<Result<()>>> {
        self.check_identity(h.as_ref())?;
        let host = &self.lane.cfg.host;
        let owner = format!("doc.builder.owner.{host}");
        let epoch = h
            .clock()
            .now()
            .timestamp_nanos_opt()
            .context("invalid builder start")?;
        let generation = replace(
            h.as_ref(),
            &owner,
            json!({"started":utc_stamp(h.clock().now())}),
        )
        .await?;
        let lane = self.lane.clone();
        tokio::task::spawn_blocking(move || {
            lane.exec
                .set_owner(i128::from(epoch), generation)
                .and_then(|()| lane.exec.take_over(&Cancel::default()))
                .map_err(|e| anyhow::anyhow!("cannot take over: {e:?}"))
        })
        .await??;
        self.lane.reclaim_shells()?;
        let mut ownership = h.doc_watch(&owner).await?;
        ensure!(
            h.doc_get(&owner)
                .await?
                .is_some_and(|d| d.revision.0 == generation),
            "successor took over"
        );
        let mut artifacts = if h.host().is_some() {
            h.doc_watch(landing::WAKE).await?
        } else {
            futures::stream::pending().boxed()
        };
        self.reconcile_runs(h.clone()).await?;
        let worker = self.clone();
        Ok(tokio::spawn(async move {
            let fence = async {
                while let Some(changed) = ownership.next().await {
                    if changed?.revision.0 != generation {
                        for c in worker.active.lock().unwrap().values() {
                            c.cancel();
                        }
                        bail!("successor took over")
                    }
                }
                bail!("lost ownership")
            };
            let joins = async {
                loop {
                    tokio::select! {
                        change = artifacts.next() => { change.context("lost artifact watch")??; }
                        _ = worker.retry_due(h.as_ref()) => {}
                    }
                    // KV watches can coalesce updates. Each is a hint to
                    // reconcile all pending joins, including other tasks.
                    if h.host().is_some() {
                        worker.resume_artifacts(h.clone(), false).await?;
                    }
                    worker.resume_landings(h.as_ref()).await?;
                }
            };
            let kept = async {
                loop {
                    worker.kept_due(h.as_ref()).await;
                    worker.free_kept(h.as_ref()).await;
                }
            };
            tokio::select! {
                result = fence => result,
                result = joins => result,
                () = kept => unreachable!("the kept checkouts are retried for ever"),
            }
        }))
    }
}
