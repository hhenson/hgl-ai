//! Fence the v2 remote owner before reclaiming interrupted work.
use super::*;
use crate::waits::Shown;

/// Where the builder of `host` shows its waits.
pub(crate) fn waits_doc(host: &str) -> String {
    format!("doc.builder.waits.{host}")
}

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

/// Take the owner document. Its epoch, with the revision, is this start's marker on a
/// remote, where the highest one owns it. So the epoch follows the clock but never goes
/// back: a start after the clock was set back still comes after its predecessor. The
/// revision alone would not do, as a rebuilt hub counts from the start again.
pub(super) async fn claim(h: &dyn Hub, name: &str) -> Result<(i64, u64)> {
    loop {
        let old = h.doc_get(name).await?;
        let now = h.clock().now();
        let mut epoch = now.timestamp_nanos_opt().context("invalid builder start")?;
        if let Some(last) = old.as_ref().and_then(|d| last_epoch(&d.value)) {
            epoch = epoch.max(last.checked_add(1).context("invalid owner epoch")?);
        }
        let v = json!({"started":utc_stamp(now),"epoch":epoch});
        let wrote = match old {
            Some(d) => h.doc_update(name, v, d.revision).await,
            None => h.doc_create(name, v).await,
        };
        match wrote {
            Ok(rev) => return Ok((epoch, rev.0)),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

// A document from before `epoch` names its start to the second, and its marker had the
// nanoseconds: take the end of that second.
fn last_epoch(owner: &Value) -> Option<i64> {
    owner["epoch"].as_i64().or_else(|| {
        let started = hgl_ai_kit::clock::parse_stamp(owner["started"].as_str()?)?;
        started.timestamp_nanos_opt()?.checked_add(999_999_999)
    })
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
        self.lane
            .cfg
            .waits
            .pause(clock.as_ref(), |w| w.kept_retry)
            .await;
    }

    pub(super) async fn retry_due(&self, h: &dyn Hub) {
        self.retry_landing.notified().await;
        let clock = h.clock();
        clock
            .until(clock.now() + chrono::Duration::seconds(30))
            .await;
    }

    /// The waits in force before the first command. With a bad table these are the last
    /// good ones, which the hub still has from before the restart.
    pub(super) async fn first_waits(&self, h: &dyn Hub) -> Result<Shown> {
        let cfg = &self.lane.cfg;
        let last = h.doc_get(&waits_doc(&cfg.host)).await?;
        if let Some(last) = last.and_then(|d| serde_json::from_value::<Shown>(d.value).ok()) {
            cfg.waits.restore(last.in_force);
        }
        let shown = cfg.waits.shown();
        replace(h, &waits_doc(&cfg.host), serde_json::to_value(&shown)?).await?;
        Ok(shown)
    }

    /// Read the waits again when it is time, and show a change. `shown` is what the hub
    /// has, `None` after a write that failed.
    pub(super) async fn next_waits(&self, h: &dyn Hub, shown: &mut Option<Shown>) {
        let cfg = &self.lane.cfg;
        let clock = h.clock();
        cfg.waits.pause(clock.as_ref(), |w| w.reread).await;
        cfg.waits.reread();
        let now = cfg.waits.shown();
        if shown.as_ref() == Some(&now) {
            return;
        }
        *shown = None;
        let wrote = match serde_json::to_value(&now) {
            Ok(value) => replace(h, &waits_doc(&cfg.host), value).await,
            Err(error) => Err(error.into()),
        };
        match wrote {
            Ok(_) => *shown = Some(now),
            Err(error) => tracing::warn!(%error, "cannot show the waits in force"),
        }
    }

    pub async fn shutdown_remote(&self) {
        self.lane.disconnect().await;
    }
    pub async fn start(&self, h: Bus) -> Result<tokio::task::JoinHandle<Result<()>>> {
        self.check_identity(h.as_ref())?;
        let host = &self.lane.cfg.host;
        let owner = format!("doc.builder.owner.{host}");
        let (epoch, generation) = claim(h.as_ref(), &owner).await?;
        let mut shown = Some(self.first_waits(h.as_ref()).await?);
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
        self.beat(h.as_ref()).await?;
        self.reconcile_runs(h.clone()).await?;
        let worker = self.clone();
        Ok(tokio::spawn(async move {
            let fence = async {
                while let Some(changed) = ownership.next().await {
                    if changed?.revision.0 != generation {
                        // Before the cancels: a cancelled build must find that its
                        // record now belongs to the successor.
                        worker.fenced.cancel();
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
                    if let Err(error) = worker.resume_landings(h.as_ref()).await {
                        tracing::warn!(%error, "listing the landings needs retry");
                        worker.retry_landing.notify_one();
                    }
                }
            };
            let kept = async {
                loop {
                    worker.kept_due(h.as_ref()).await;
                    worker.free_kept(h.as_ref()).await;
                }
            };
            let waits = async {
                loop {
                    worker.next_waits(h.as_ref(), &mut shown).await;
                }
            };
            tokio::select! {
                result = fence => result,
                result = joins => result,
                () = waits => unreachable!("the waits are read for ever"),
                () = kept => unreachable!("the kept checkouts are retried for ever"),
                () = worker.beats(h.as_ref()) => unreachable!("the beats go on for ever"),
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::{Clock as _, hub::memory::MemoryHub};

    const OWNER: &str = "doc.builder.owner.host-a";

    #[tokio::test]
    async fn a_start_after_the_clock_went_back_has_the_higher_epoch() {
        let (memory, clock) = MemoryHub::scripted();
        let h = memory.connect("builder");
        // A new hub: the epoch is the clock's.
        let (first, _) = claim(&h, OWNER).await.unwrap();
        assert_eq!(Some(first), clock.now().timestamp_nanos_opt());
        clock.set(clock.now() - chrono::Duration::hours(2));
        let (second, _) = claim(&h, OWNER).await.unwrap();
        assert_eq!(second, first + 1);
        clock.advance(chrono::Duration::hours(3));
        let (third, _) = claim(&h, OWNER).await.unwrap();
        assert_eq!(Some(third), clock.now().timestamp_nanos_opt());

        // A document without the field: its marker was in the second that it names.
        let started = utc_stamp(clock.now());
        replace(&h, OWNER, json!({"started":started}))
            .await
            .unwrap();
        let marker = clock.now() + chrono::Duration::nanoseconds(999_999_999);
        clock.set(clock.now() - chrono::Duration::hours(2));
        let (fourth, _) = claim(&h, OWNER).await.unwrap();
        assert!(Some(fourth) > marker.timestamp_nanos_opt());
    }

    #[tokio::test]
    async fn the_later_of_two_racing_starts_has_the_higher_epoch() {
        let (memory, _clock) = MemoryHub::scripted();
        let h = memory.connect("builder");
        let old = claim(&h, OWNER).await.unwrap();
        let gate = memory.gate(&format!("put:{OWNER}"));
        let late = async {
            gate.reached().await;
            let won = claim(&h, OWNER).await.unwrap();
            gate.open();
            won
        };
        let (last, first) = tokio::join!(claim(&h, OWNER), late);
        let last = last.unwrap();
        assert!(old.0 < first.0 && first.0 < last.0);
    }
}
