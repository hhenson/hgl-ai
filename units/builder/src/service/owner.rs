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

impl Worker {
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
                while let Some(change) = artifacts.next().await {
                    worker.changed(h.as_ref(), &change?.value).await?;
                }
                bail!("lost artifact watch")
            };
            tokio::select! {
                result = fence => result,
                result = joins => result,
            }
        }))
    }
}
