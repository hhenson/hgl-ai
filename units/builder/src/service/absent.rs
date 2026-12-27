//! The builds of a builder that is away for longer than `waits.absent_for` (hgl-ai#6162). A
//! peer that can run such a build takes it over, with its ID and what was asked. The one
//! write of the record decides: it is for the revision that the peer read, so of two peers
//! one gets it, and every later write of the former builder fails. That builder may come
//! back at any time. It then stops its attempt and frees the checkout.
use super::*;
use hgl_ai_kit::clock::Time;
use std::{collections::btree_map::Entry, time::Duration};

/// What to keep of a build that starts anew elsewhere, besides what was asked. The rest is
/// of the former attempt.
const KEPT: [&str; 6] = [
    "started_at",
    "landing",
    "retry_of",
    "automatic_retry",
    "without",
    "replaces",
];

/// What a builder that is away left.
struct Left {
    /// Its last sign. After a later one, its builds are listed again.
    last: Time,
    /// Its builds that still wait for a peer, or for the word that they have ended.
    ids: BTreeSet<String>,
    /// Those that this builder has left once to a peer that suits them better.
    passed: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct Absent {
    hosts: BTreeMap<String, Left>,
    /// The builds whose record this builder has written, or may have, and not started yet.
    taking: BTreeSet<String>,
}

impl Worker {
    /// Look again and again for work to take over. Never returns.
    pub(super) async fn follow_absent(&self, h: &Bus) {
        if h.host().is_none() {
            return std::future::pending().await;
        }
        let clock = h.clock();
        let mut known = Absent::default();
        loop {
            let waits = &self.lane.cfg.waits;
            waits.pause(clock.as_ref(), |w| w.alive_every).await;
            if let Err(error) = self.look_absent(h, &mut known).await {
                tracing::warn!(%error, "cannot look for the builds of absent builders");
            }
        }
    }

    /// Stop the builds here that a peer has taken over. Their writes fail anyway, but a long
    /// step writes nothing.
    pub(super) async fn stop_moved(&self, h: &dyn Hub) -> Result<()> {
        if h.host().is_none() {
            return Ok(());
        }
        let ids: Vec<_> = self.active.lock().unwrap().keys().cloned().collect();
        for id in ids {
            let row = h.doc_get(&key(&id)).await?;
            if row.is_some_and(|d| d.value["host"] != self.lane.cfg.host)
                && let Some(cancel) = self.active.lock().unwrap().get(&id)
            {
                tracing::warn!(%id, "a peer has taken over this build");
                cancel.cancel();
            }
        }
        Ok(())
    }

    /// Whether a build that is taken over could start here now, but for its turn.
    async fn takes_over(&self, h: &dyn Hub) -> Result<bool> {
        Ok(*self.admits.borrow()
            && !self.starts_none()
            && self.lane.available()
            && !self.lane.refuses()
            && self.leads(h).await?
            && routing::control(h, &self.lane.cfg.host).await? == "active")
    }

    /// One look at the builders that are away, and at what each of them left.
    pub(super) async fn look_absent(&self, h: &Bus, known: &mut Absent) -> Result<()> {
        self.stop_moved(h.as_ref()).await?;
        for id in known.taking.clone() {
            match self.settle_taken(h, &id).await {
                Err(error) if is_away(&error) => return Err(error),
                Err(error) => tracing::warn!(%id, %error, "cannot start a build taken over"),
                Ok(()) => {}
            }
            known.taking.remove(&id);
        }
        let grace = self.lane.cfg.waits.get().absent_for;
        if grace.is_zero() || !self.takes_over(h.as_ref()).await? {
            return Ok(());
        }
        let absent = alive::absent(h.as_ref(), &self.lane.cfg.host, grace).await?;
        let Absent { hosts, taking } = known;
        hosts.retain(|host, left| absent.get(host) == Some(&left.last));
        for (host, last) in absent {
            let left = match hosts.entry(host.clone()) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => new.insert(Left {
                    last,
                    ids: left_by(h.as_ref(), &host).await?,
                    passed: BTreeSet::new(),
                }),
            };
            for id in left.ids.clone() {
                let done = self.take_over(h, &id, &host, grace, &mut left.passed, taking);
                match done.await {
                    Ok(true) => {
                        left.ids.remove(&id);
                    }
                    Ok(false) => {}
                    Err(error) if is_away(&error) => return Err(error),
                    Err(error) => tracing::warn!(%id, %error, "cannot take over a build"),
                }
            }
        }
        Ok(())
    }

    /// Take over the build `id` of `host`, which is away. `false`: look at it again.
    async fn take_over(
        &self,
        h: &Bus,
        id: &str,
        host: &str,
        grace: Duration,
        passed: &mut BTreeSet<String>,
        taking: &mut BTreeSet<String>,
    ) -> Result<bool> {
        let (hub, here) = (h.as_ref(), self.lane.cfg.host.as_str());
        let saved = h.doc_get(&key(id)).await?;
        let row = match &saved {
            Some(d) => d.value.clone(),
            None => match submission(hub, id).await? {
                Some(row) => row,
                None => return Ok(true),
            },
        };
        if row["host"] != host {
            return Ok(true);
        }
        if saved.is_some() && !pending(&row) {
            // It has its result, which nobody was told. That stands, whoever tells it.
            if row["published"] != true {
                if !alive::is_absent(hub, here, host, grace).await? {
                    return Ok(false);
                }
                Box::pin(self.publish_ended(hub, id)).await?;
            }
            return Ok(true);
        }
        // An earlier attempt here, before the build moved away, must be over.
        if self.active.lock().unwrap().contains_key(id) || self.held_beside(id) || self.kept.has(id)
        {
            return Ok(false);
        }
        let over = self.task_over(hub, &row).await?;
        if !over {
            match self.takeover(hub, &row, None).await? {
                None => return Ok(false),
                // Each looks by its own data, so the best one may not see itself as that. A
                // second look here takes the build all the same.
                Some(best) if best != here && passed.insert(id.to_owned()) => return Ok(false),
                Some(_) => {}
            }
            let fit = self.takeover(hub, &row, Some(here)).await?;
            if fit.as_deref() != Some(here) {
                return Ok(false);
            }
        }
        let mut r = self.initial(hub, id, row["asked"].clone());
        for k in KEPT {
            if !row[k].is_null() {
                r[k] = row[k].clone();
            }
        }
        let mut moved = row["moved"].as_array().cloned().unwrap_or_default();
        moved.push(json!({"from":host,"at":utc_stamp(h.clock().now())}));
        r["moved"] = moved.into();
        if over {
            not_run(hub, &mut r, "its task has ended", Some("ended"));
        }
        self.forget_attempt(id)?;
        // Last, right before the write: a builder that is back keeps its build. It may also
        // write the record from here on, and then this write fails.
        if !alive::is_absent(hub, here, host, grace).await? {
            return Ok(false);
        }
        // The answer can be lost. The next look then starts what was written.
        taking.insert(id.to_owned());
        let wrote = match saved {
            Some(d) => h.doc_update(&d.name, r, d.revision).await,
            None => h.doc_create(&key(id), r).await,
        };
        match wrote {
            Ok(_) => {}
            Err(HubError::Conflict { .. }) => {
                taking.remove(id);
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        }
        tracing::warn!(%id, from = %host, "took over the build of a builder that is away");
        // It finds this once it is back, and stops its attempt at once.
        if let Err(error) = owner::replace(hub, &owner::late_doc(host), json!({})).await {
            tracing::warn!(%id, %error, "the former builder finds out by itself");
        }
        self.settle_taken(h, id).await?;
        taking.remove(id);
        Ok(true)
    }

    /// Start the build `id` that this builder took over, or tell that it has ended. Does
    /// nothing if the record is another's, as after a write that did not take effect.
    async fn settle_taken(&self, h: &Bus, id: &str) -> Result<()> {
        let Some(d) = h.doc_get(&key(id)).await? else {
            return Ok(());
        };
        if d.value["host"] != self.lane.cfg.host {
            return Ok(());
        }
        if d.value["status"] == "queued" {
            self.start_queued(h.clone(), id).await?;
        } else if !pending(&d.value) && d.value["published"] != true {
            Box::pin(self.publish_ended(h.as_ref(), id)).await?;
        }
        Ok(())
    }

    /// Drop what an attempt here made of the build `id`, if a peer has it now.
    pub(super) async fn forget_moved(&self, h: &dyn Hub, id: &str) {
        let here = &self.lane.cfg.host;
        let moved = |d: Doc| d.value["host"] != *here && had(&d.value, here);
        if get(h, id).await.is_ok_and(moved)
            && let Err(error) = self.forget_attempt(id)
        {
            tracing::warn!(%id, %error, "cannot remove what is left of a build that moved");
        }
    }

    /// The files of a build have its ID, so those of an attempt that counts no more would be
    /// taken for its own, or be in its way.
    fn forget_attempt(&self, id: &str) -> Result<()> {
        crate::build::check_build_id(id)?;
        let path = self.lane.cfg.root.join("artifacts").join(id);
        if path.exists() {
            std::fs::remove_dir_all(path)?;
        }
        self.lane.forget_log(id)
    }
}

/// The builds of `host` that are not over: each one that is pending or whose end was not
/// told, and each landed artifact that it submitted and made no build of.
async fn left_by(h: &dyn Hub, host: &str) -> Result<BTreeSet<String>> {
    let (mut ids, mut built) = (BTreeSet::new(), BTreeSet::new());
    for r in records(h).await? {
        let Some(id) = r["id"].as_str() else { continue };
        built.insert(id.to_owned());
        if r["host"] == host && r["published"] != true {
            ids.insert(id.to_owned());
        }
    }
    for name in h.doc_keys(CLAIMS).await? {
        if let Some(id) = name.strip_prefix(CLAIMS)
            && !built.contains(id)
            && submission(h, id).await?.is_some_and(|r| r["host"] == host)
        {
            ids.insert(id.to_owned());
        }
    }
    Ok(ids)
}

/// The queued build that the builder of the landed artifact `id` submitted. One that ended
/// without a builder is no work, and `submit_owned` finishes it.
async fn submission(h: &dyn Hub, id: &str) -> Result<Option<Value>> {
    let claim = h.doc_get(&claim_doc(id)).await?;
    let row = claim.map(|d| d.value["submission"].clone());
    Ok(row.filter(|r| r["status"] == "queued"))
}
