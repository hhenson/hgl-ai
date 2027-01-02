//! The builds of a builder that is away for longer than `waits.absent_for` (hgl-ai#6162). A
//! peer that can run such a build takes it over, with its ID and what was asked. The one
//! write of the record decides: it is for the revision that the peer read, so of two peers
//! one gets it, and every later write of the former builder fails. That builder may come
//! back at any time. It then stops its attempt and frees the checkout.
use super::routing::ready::For;
use super::*;
use hgl_ai_kit::clock::Time;
use std::time::Duration;

/// What to keep of a build that starts anew elsewhere, besides what was asked. The rest is
/// of the former attempt.
const KEPT: [&str; 18] = [
    "asked_order",
    "reservation_parent",
    "reservation_ended",
    "ready_main",
    "started_at",
    "admitted",
    "openings",
    "landing",
    "landing_seq",
    "retry_of",
    "automatic_retry",
    "again_of",
    "without",
    "replaces",
    "batch",
    "main_head",
    "main_place",
    "ask",
];

/// Carry [`KEPT`] from `row` to `next`, and the rank, also of a record that has none yet.
pub(super) fn keep(row: &Value, next: &mut Value) {
    for k in KEPT {
        if !row[k].is_null() {
            next[k] = row[k].clone();
        }
    }
    next["rank"] = json!(rank::of_record(row));
}

/// The commit of main and the recipe revision that an attempt of the build `r` had chosen,
/// or null. Main can have moved on since.
pub(super) fn resolved(r: &Value) -> Value {
    match r["checked_base"].is_string() {
        true => json!({"main":r["checked_base"],"recipe_rev":r["recipe_rev"]}),
        // None did since it moved here.
        false => r["resolved"].clone(),
    }
}

pub(super) fn sdk_mismatch(r: &Value, host: &str) -> bool {
    r["moved"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|m| m["from"] == host && m["sdk_mismatch"] == true)
}

fn carry_attempt(h: &dyn Hub, row: &Value, r: &mut Value, resolved: Value, mismatch: bool) {
    keep(row, r);
    if !resolved.is_null() {
        r["resolved"] = resolved;
    }
    r["moved"] = row["moved"].clone();
    let mismatch = mismatch || row["compile_return"].is_string();
    moves(h, r, &row["host"], mismatch);
}

/// Note in `r` that it moves away from the host `from`.
pub(super) fn moves(h: &dyn Hub, r: &mut Value, from: &Value, mismatch: bool) {
    let mut moved = r["moved"].as_array().cloned().unwrap_or_default();
    let mut movement = json!({"from":from,"at":utc_stamp(h.clock().now())});
    if mismatch {
        movement["sdk_mismatch"] = true.into();
    }
    moved.push(movement);
    r["moved"] = moved.into();
}

/// Why a build ends whose task ended while it moved.
pub(super) const TASK_OVER: &str = "its task has ended";

/// What this builder knows of one that is away.
struct Left {
    /// Its last sign. After a later one, this is of an earlier absence.
    last: Time,
    /// Its builds that this builder has left once to a peer that suits them better.
    passed: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct Absent {
    hosts: BTreeMap<String, Left>,
    /// The builds whose record this builder has written, or may have, and not started yet.
    taking: BTreeSet<String>,
}

impl Worker {
    /// Placement had no comparison. Give the actual compile to a capable
    /// peer before claiming work or executing any steps on this checkout.
    pub(super) async fn queue_compile_on(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        host: &str,
        cancel: &Cancel,
    ) -> Result<()> {
        let id = field(&d.value, "id")?.to_owned();
        if had(&d.value, host) {
            return self.offer_compile_return(h, d, host, cancel).await;
        }
        let guard = self.pack_changes.lock().await;
        loop {
            self.check_owner(&d.value)?;
            ensure!(!self.fenced.is_cancelled(), "successor took over");
            let mut next = self.initial(h, &id, d.value["asked"].clone());
            next["host"] = host.into();
            carry_attempt(h, &d.value, &mut next, resolved(&d.value), true);
            match h.doc_update(&d.name, next, d.revision).await {
                Ok(_) => break,
                Err(HubError::Conflict { .. }) if self.merge_end(h, d).await? => continue,
                Err(e) => return Err(e.into()),
            }
        }
        drop(guard);
        // The pack sweep also finds this queue entry after a lost wake.
        owner::replace(h, &owner::late_doc(host), json!({})).await?;
        Ok(())
    }

    // Keep ownership until the former host has stopped its earlier attempt.
    // Changing host back immediately could let that attempt recover this job
    // as its own. The receiver alone changes ownership, by revision.
    async fn offer_compile_return(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        host: &str,
        cancel: &Cancel,
    ) -> Result<()> {
        let mut changes = h.doc_watch(&d.name).await?;
        {
            let _guard = self.pack_changes.lock().await;
            d.value["compile_return"] = host.into();
            d.value.as_object_mut().unwrap().remove("taking_tree");
            self.save_sure(h, d).await?;
        }
        let clock = h.clock();
        loop {
            owner::replace(h, &owner::late_doc(host), json!({})).await?;
            let current = h.doc_get(&d.name).await?.context("lost compile")?;
            if current.value["host"] != self.lane.cfg.host {
                return Ok(());
            }
            self.check_owner(&current.value)?;
            ensure!(
                current.value["compile_return"] == host && pending(&current.value),
                "compile return superseded"
            );
            let now = alive::hub_now(h, &self.lane.cfg.host).await?;
            ensure!(
                alive::seen(h, host, now).await?.runs,
                "return destination went away"
            );
            tokio::select! {
                change = changes.next() => { change.context("lost compile watch")??; }
                () = cancelled(cancel) => bail!("ended"),
                () = self.lane.cfg.waits.pause(clock.as_ref(), |w| w.look_retry) => {}
            }
        }
    }

    pub(super) async fn accept_compile_return(&self, h: &dyn Hub, offer: &Doc) -> Result<bool> {
        let row = &offer.value;
        let here = &self.lane.cfg.host;
        let id = field(row, "id")?;
        if row["compile_return"] != *here
            || row["host"] == *here
            || !pending(row)
            || !crate::lane::compile::kept_repository(asked_body(&row["asked"]))
            || !had(row, here)
            || sdk_mismatch(row, here)
            || self.slots.awaits_look()
            || !self.leads(h).await?
        {
            return Ok(false);
        }
        let _guard = self.pack_changes.lock().await;
        if !self.clear_returning_attempt(h, id, offer).await? {
            return Ok(false);
        }
        let mut next = self.initial(h, id, row["asked"].clone());
        carry_attempt(h, row, &mut next, resolved(row), true);
        match h.doc_update(&offer.name, next, offer.revision).await {
            Ok(_) => Ok(true),
            Err(HubError::Conflict { .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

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

    /// Whether a build could start here now, but for its turn and for a drain.
    pub(super) async fn can_start(&self, h: &dyn Hub) -> Result<bool> {
        Ok(*self.admits.borrow()
            && !self.starts_none()
            && self.lane.available()
            && !self.lane.refuses()
            && self.leads(h).await?)
    }

    /// Whether this builder takes on builds that nobody sent here.
    pub(super) async fn takes_over(&self, h: &dyn Hub) -> Result<bool> {
        Ok(self.can_start(h).await? && routing::control(h, &self.lane.cfg.host).await? == "active")
    }

    /// One look at the builders that are away, and at what each of them left.
    pub(super) async fn look_absent(&self, h: &Bus, known: &mut Absent) -> Result<()> {
        self.stop_moved(h.as_ref()).await?;
        self.stop_superseded(h.as_ref()).await?;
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
        if absent.is_empty() {
            return Ok(());
        }
        // Listed anew each time. A write can give a builder a build after its last sign, as
        // that of a peer which took one over and went away too.
        for (id, host) in self.unfinished(h.as_ref()).await? {
            let Some(&last) = absent.get(&host) else {
                continue;
            };
            let left = hosts.entry(host.clone()).or_insert_with(|| Left {
                last,
                passed: BTreeSet::new(),
            });
            let done = self.take_over(h, &id, &host, grace, &mut left.passed, taking);
            match done.await {
                Err(error) if is_away(&error) => return Err(error),
                Err(error) => tracing::warn!(%id, %error, "cannot take over a build"),
                Ok(()) => {}
            }
        }
        Ok(())
    }

    /// The builds that a peer may have to take care of, each with its builder: each one that
    /// is pending, or that did not run and was not told, and each landed artifact that was
    /// submitted and has no build. A result is its builder's own to tell: who reads it goes
    /// by the identity that states it, and its files are there.
    async fn unfinished(&self, h: &dyn Hub) -> Result<Vec<(String, String)>> {
        let history = self.history(h).await?;
        let mut found = Vec::new();
        for (name, d) in history.iter() {
            if d.value["published"] != true
                && !judged(&d.value)
                && let (Some(id), Some(host)) =
                    (name.strip_prefix(PREFIX), d.value["host"].as_str())
            {
                found.push((id.to_owned(), host.to_owned()));
            }
        }
        for name in h.doc_keys(CLAIMS).await? {
            if let Some(id) = name.strip_prefix(CLAIMS)
                && !history.contains_key(&key(id))
                && let Some(row) = submission(h, id).await?
            {
                found.push((id.to_owned(), field(&row, "host")?.to_owned()));
            }
        }
        Ok(found)
    }

    /// Take over the build `id` of `host`, which is away. What cannot move now is looked at
    /// again.
    async fn take_over(
        &self,
        h: &Bus,
        id: &str,
        host: &str,
        grace: Duration,
        passed: &mut BTreeSet<String>,
        taking: &mut BTreeSet<String>,
    ) -> Result<()> {
        let (hub, here) = (h.as_ref(), self.lane.cfg.host.as_str());
        let saved = h.doc_get(&key(id)).await?;
        let row = match &saved {
            Some(d) => d.value.clone(),
            None => match submission(hub, id).await? {
                Some(row) => row,
                None => return Ok(()),
            },
        };
        // One without a place waits for a choice, which every builder follows.
        if row["host"] != host || judged(&row) || accepted::is_unplaced(&row) {
            return Ok(());
        }
        if saved.is_some() && !pending(&row) {
            // It did not run, and nobody was told. That stands, whoever tells it.
            if row["published"] != true && alive::is_absent(hub, here, host, grace).await? {
                Box::pin(self.publish_ended(hub, id)).await?;
            }
            return Ok(());
        }
        // An earlier attempt here, before the build moved away, must be over.
        if self.active.lock().unwrap().contains_key(id) || self.held_beside(id) || self.kept.has(id)
        {
            return Ok(());
        }
        // Neither needs a builder that could run it.
        let ended = match self.superseded(hub, &row).await? {
            Some(by) => Some((superseded::reason(&by), Some(by), Some("ended"))),
            None => match self.replaced_landing(hub, &row).await? {
                Some(by) => Some((landing::replaced_reason(&by), Some(by), None)),
                None if self.task_over(hub, &row).await? => {
                    Some((TASK_OVER.into(), None, Some("ended")))
                }
                None => None,
            },
        };
        let over = ended.is_some();
        // A release that has chosen its packages is of those very builds, which are only there.
        if !over && !row["packed"].is_null() {
            return Ok(());
        }
        if !over && sdk_mismatch(&row, here) {
            return Ok(());
        }
        let resolved = resolved(&row);
        let mut r = self.initial(hub, id, row["asked"].clone());
        let budget = match over {
            true => None,
            false => self.budget_for(hub, &row).await?,
        };
        if !over && (accepted::is_placed(&row) || budget.is_some()) {
            let request = &row["asked"]["request"];
            let choice = self
                .choose_ready(hub, &row, &resolved, For::Recovery, budget.as_ref())
                .await?;
            if choice["host"] != here {
                return Ok(());
            }
            self.verify_ready(hub, request, &resolved, For::Recovery, budget.as_ref())
                .await?;
            r[accepted::reason_key(&row)] = choice["reason"].clone();
        } else if !over {
            match self.takeover(hub, &row, None).await? {
                None => return Ok(()),
                // Each looks by its own data, so the best one may not see itself as that. A
                // second look here takes the build all the same.
                Some(best) if best != here && passed.insert(id.to_owned()) => return Ok(()),
                Some(_) => {}
            }
            let fit = self.takeover(hub, &row, Some(here)).await?;
            if fit.as_deref() != Some(here) {
                return Ok(());
            }
        }
        carry_attempt(hub, &row, &mut r, resolved, false);
        if let Some((why, by, cause)) = ended {
            if accepted::is_placed(&row) {
                let key = accepted::reason_key(&row);
                r[key] = row[key].clone();
            }
            if let Some(by) = by {
                r["superseded_by"] = by.into();
            }
            not_run(hub, &mut r, &why, cause);
        }
        // On a first visit there is no old attempt here. Any files may
        // already belong to a direct transfer that won during placement.
        crate::build::check_build_id(id)?;
        let returning = if had(&row, here) {
            let Some(previous) = &saved else {
                return Ok(());
            };
            let guard = self.pack_changes.lock().await;
            if !self.clear_returning_attempt(hub, id, previous).await? {
                return Ok(());
            }
            Some(guard)
        } else {
            None
        };
        // The last look, right before the write. A builder whose sign is there by now keeps its
        // build. From here on only a write of the record itself comes before this one: a
        // sign is another document, so one that comes in between is too late, and the
        // builder finds its build gone.
        if !alive::is_absent(hub, here, host, grace).await? {
            return Ok(());
        }
        // The answer can be lost. The next look then starts what was written.
        taking.insert(id.to_owned());
        let wrote = match saved {
            Some(d) => h.doc_update(&d.name, r, d.revision).await,
            None => h.doc_create(&key(id), r).await,
        };
        drop(returning);
        match wrote {
            Ok(_) => {}
            Err(HubError::Conflict { .. }) => {
                taking.remove(id);
                return Ok(());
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
        Ok(())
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

    // Callers hold pack_changes from this recheck through the ownership
    // write. Either the queue watch or an absence scan may claim a return.
    async fn clear_returning_attempt(&self, h: &dyn Hub, id: &str, previous: &Doc) -> Result<bool> {
        if get(h, id).await?.revision != previous.revision
            || self.active.lock().unwrap().contains_key(id)
            || self.held_beside(id)
            || self.kept.has(id)
            || self.lane.holds(id)
            || self.slots.writing(id)
        {
            return Ok(false);
        }
        self.forget_attempt(id)?;
        Ok(true)
    }

    /// Drop what an attempt here made of the build `id`, if a peer has it now.
    pub(super) async fn forget_moved(&self, h: &dyn Hub, id: &str) {
        let _guard = self.pack_changes.lock().await;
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

/// The queued build that the builder of the landed artifact `id` submitted. One that ended
/// without a builder is no work, and `submit_owned` finishes it.
async fn submission(h: &dyn Hub, id: &str) -> Result<Option<Value>> {
    let claim = h.doc_get(&claim_doc(id)).await?;
    let row = claim.map(|d| d.value["submission"].clone());
    Ok(row.filter(|r| r["status"] == "queued"))
}
