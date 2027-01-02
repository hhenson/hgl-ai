//! Fence the v2 remote owner before reclaiming interrupted work.
use super::*;
use crate::waits::{Live, Shown};
use hgl_ai_kit::clock::Time;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Where the builder of `host` shows its waits.
pub(crate) fn waits_doc(host: &str) -> String {
    format!("doc.builder.waits.{host}")
}

pub(crate) async fn replace(h: &dyn Hub, name: &str, v: Value) -> Result<u64> {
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

/// Written when a builder of `host` that has lost the lane still accepted a build, or
/// could not give a checkout back.
pub(super) fn late_doc(host: &str) -> String {
    format!("doc.builder.late.{host}")
}

pub(super) fn owner_doc(host: &str) -> String {
    format!("doc.builder.owner.{host}")
}

/// Take the owner document. Its epoch, with the revision, is this start's marker on a
/// remote, where the highest one owns it. So the epoch follows the clock but never goes
/// back: a start after the clock was set back still comes after its predecessor. The
/// revision alone would not do, as a rebuilt hub counts from the start again. Such a hub
/// has no document either: `known` is then the last epoch that the remote knows.
pub(super) async fn claim(h: &dyn Hub, name: &str, known: Option<i64>) -> Result<(i64, u64)> {
    loop {
        let old = h.doc_get(name).await?;
        let now = h.clock().now();
        let mut epoch = now.timestamp_nanos_opt().context("invalid builder start")?;
        if let Some(last) = old.as_ref().map_or(known, |d| last_epoch(&d.value)) {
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

/// The repository and task whose checkouts a build uses; no task for those of main.
pub(super) type Place = (String, Option<u64>);

pub(super) fn place(r: &Value) -> Place {
    (r["repo"].as_str().unwrap_or_default().into(), task_issue(r))
}

/// The ended builds whose checkout an unproven command may still write. Each one's record
/// keeps `taking_tree`, so a restart finds it again. With when each one ended. The sender
/// tells of each one that is added, as nothing else may change at that time.
#[derive(Default)]
pub(super) struct Kept(
    Mutex<BTreeMap<String, (Place, Option<Time>)>>,
    tokio::sync::watch::Sender<()>,
);

impl Kept {
    /// Keep the build of the ended row `r` if its checkout is not free yet.
    pub(super) fn add(&self, r: &Value) {
        if r["taking_tree"] == true {
            self.hold(r);
        }
    }

    /// Keep the build of `r`, whose checkout tree lists, whatever its row says.
    fn hold(&self, r: &Value) {
        if let Some(id) = r["id"].as_str() {
            let ended = r["ended_at"].as_str().and_then(crate::parse_stamp);
            self.0.lock().unwrap().insert(id.into(), (place(r), ended));
            self.1.send_replace(());
        }
    }

    pub(super) fn has(&self, id: &str) -> bool {
        self.0.lock().unwrap().contains_key(id)
    }

    /// Leave all others to the next builder.
    pub(super) fn only(&self, own: impl Fn(&str) -> bool) {
        self.0.lock().unwrap().retain(|id, _| own(id));
    }

    /// Changes after a build was added.
    pub(super) fn added(&self) -> tokio::sync::watch::Receiver<()> {
        self.1.subscribe()
    }

    /// When the build `id` ended, if its checkout is still not free.
    pub(super) fn since(&self, id: &str) -> Option<Time> {
        self.0.lock().unwrap().get(id)?.1
    }
}

/// The waits as the hub has them, with the epoch of the start that wrote them.
#[derive(Serialize, Deserialize)]
struct Posted {
    owner: i64,
    #[serde(flatten)]
    shown: Shown,
}

/// With a bad table: the last good waits, which the hub still has from the builder before.
pub(crate) async fn restore_waits(h: &dyn Hub, host: &str, waits: &Live) -> Result<()> {
    let last = h.doc_get(&waits_doc(host)).await?;
    if let Some(baseline) = last.and_then(|doc| {
        // Before live overrides, the effective waits were the host-file baseline.
        // New rows always distinguish a missing baseline with an explicit null.
        let legacy = doc.value.get("host_file").is_none();
        let last: Posted = serde_json::from_value(doc.value).ok()?;
        if legacy {
            Some(last.shown.in_force)
        } else {
            last.shown.host_file
        }
    }) {
        waits.restore(baseline);
    }
    Ok(())
}

/// Show the waits in force, unless a later start has shown its own.
async fn post_waits(h: &dyn Hub, host: &str, owner: i64, shown: &Shown) -> Result<()> {
    let v = serde_json::to_value(Posted {
        owner,
        shown: shown.clone(),
    })?;
    post_own(h, &waits_doc(host), owner, v).await
}

/// Write the document `name`, unless a later start than `owner` has written it. `v` names
/// the `owner` too.
pub(super) async fn post_own(h: &dyn Hub, name: &str, owner: i64, v: Value) -> Result<()> {
    loop {
        let wrote = match h.doc_get(name).await? {
            Some(d) => {
                ensure!(
                    d.value["owner"].as_i64().is_none_or(|last| last <= owner),
                    "successor took over"
                );
                h.doc_update(name, v.clone(), d.revision).await
            }
            None => h.doc_create(name, v.clone()).await,
        };
        match wrote {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// What a former builder may have left since this one looked.
struct Look {
    queue: bool,
    checkouts: bool,
}

impl Look {
    const ALL: Look = Look {
        queue: true,
        checkouts: true,
    };
}

impl Worker {
    /// Whether to look again: the look failed, and its retry is then due.
    fn looked(&self, what: &str, result: Result<()>) -> bool {
        if let Err(error) = &result {
            tracing::warn!(%error, "listing the {what} needs retry");
            self.retry_landing.notify_one();
        }
        result.is_err()
    }

    fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Another owner has the lane: end all that runs here, and write nothing of it.
    pub(super) fn fence(&self) {
        // Before the cancels: a cancelled build must find that its record now belongs to
        // the successor.
        self.fenced.cancel();
        for c in self.active.lock().unwrap().values() {
            c.cancel();
        }
    }

    /// Whether no other worker has taken the lane since this one did.
    pub(super) async fn leads(&self, h: &dyn Hub) -> Result<bool> {
        if self.fenced.is_cancelled() {
            return Ok(false);
        }
        if self.generation() == 0 {
            return Ok(true);
        }
        let owner = h.doc_get(&owner_doc(&self.lane.cfg.host)).await?;
        Ok(owner.is_some_and(|d| d.revision.0 == self.generation()))
    }

    /// A pending record that a later owner took is no longer this worker's to end.
    pub(super) fn check_owner(&self, r: &Value) -> Result<()> {
        ensure!(
            r["host"] == self.lane.cfg.host,
            "another builder has this build now"
        );
        let later = r["owner"].as_u64().is_some_and(|n| n > self.generation());
        ensure!(self.generation() == 0 || !later, "successor took over");
        Ok(())
    }

    /// Whether build `id`, which has stopped here, is a successor's now.
    pub(super) async fn lost(&self, h: &dyn Hub, id: &str) -> bool {
        self.owns(h, id).await == Some(false)
    }

    /// Whether build `id` is still this worker's. `None`: the hub does not say.
    pub(super) async fn owns(&self, h: &dyn Hub, id: &str) -> Option<bool> {
        if self.fenced.is_cancelled() {
            return Some(false);
        }
        let d = get(h, id).await.ok()?;
        Some(self.check_owner(&d.value).is_ok())
    }

    /// Have the successor look again at the queue and at the checkouts.
    pub(super) async fn wake_successor(&self, h: &dyn Hub) -> Result<()> {
        replace(h, &late_doc(&self.lane.cfg.host), json!({})).await?;
        Ok(())
    }

    /// Take a pending record: its new revision ends every earlier owner's write to it.
    pub(super) async fn claim_record(&self, h: &dyn Hub, mut d: Doc) -> Result<Doc> {
        while pending(&d.value) && self.generation() != 0 {
            self.check_owner(&d.value)?;
            if d.value["owner"] == self.generation() {
                break;
            }
            d.value["owner"] = self.generation().into();
            match h.doc_update(&d.name, d.value.clone(), d.revision).await {
                Ok(revision) => {
                    d.revision = revision;
                    break;
                }
                Err(HubError::Conflict { .. }) => {
                    d = h.doc_get(&d.name).await?.context("lost build record")?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(d)
    }

    /// Take the queued record of build `id`, and whether its end is asked for. `None`: it is
    /// not this worker's to start. An error of the hub says nothing of an accepted build,
    /// which waits for the next try.
    pub(super) async fn take_queued(
        &self,
        h: &dyn Hub,
        id: &str,
        cancel: &Cancel,
    ) -> Result<Option<(Doc, bool)>> {
        loop {
            let error = match self.claim_queued(h, id).await {
                Err(error) if error.is::<HubError>() => error,
                taken => return taken,
            };
            tracing::warn!(%id, %error, "cannot take a queued build yet");
            let clock = h.clock();
            tokio::select! {
                () = cancelled(cancel) => bail!("ended"),
                () = cancelled(&self.shutdown) => return Ok(None),
                () = self.lane.cfg.waits.pause(clock.as_ref(), |w| w.owner_retry) => {}
            }
        }
    }

    async fn claim_queued(&self, h: &dyn Hub, id: &str) -> Result<Option<(Doc, bool)>> {
        if !self.leads(h).await? {
            return Ok(None);
        }
        let queued = |d: &Doc| {
            d.value["host"] == self.lane.cfg.host
                && d.value["status"] == "queued"
                && !accepted::is_unplaced(&d.value)
        };
        let d = get(h, id).await?;
        if !queued(&d) {
            return Ok(None);
        }
        // Only the job itself takes its record. Another write to it here would make the
        // job's next one fail.
        let mut d = self.claim_record(h, d).await?;
        if !queued(&d) {
            return Ok(None);
        }
        // A peer can assign a kept compile after resolving the trigger.
        // Only this host knows its executor.
        if d.value["moved"].is_array()
            && crate::lane::compile::kept_repository(asked_body(&d.value["asked"]))
        {
            d.value["executor"] = self.lane.exec.kind().into();
        }
        let end_asked = self.end_asked(h, id).await?;
        Ok(Some((d, end_asked)))
    }

    /// Start the queued builds that an earlier owner still accepted after this one had
    /// looked at the queue.
    pub(super) async fn adopt(&self, h: &Bus) -> Result<()> {
        if self.shutdown.is_cancelled() {
            return Ok(());
        }
        for doc in self.history(h.as_ref()).await?.values() {
            let r = &doc.value;
            let id = field(r, "id")?;
            // The same request may come here meanwhile. The job that starts first takes
            // the record.
            if r["compile_return"] == self.lane.cfg.host
                && self.accept_compile_return(h.as_ref(), doc).await?
                || r["host"] == self.lane.cfg.host
                    && r["status"] == "queued"
                    && !accepted::is_unplaced(r)
            {
                self.dispatch(h.clone(), id.into());
            }
        }
        Ok(())
    }

    pub(super) async fn free_owned(&self, h: &dyn Hub, id: &str) -> Result<bool> {
        Ok(self.release_owned(h, id).await? == Outcome::Freed)
    }

    pub(super) async fn release_owned(&self, h: &dyn Hub, id: &str) -> Result<Outcome> {
        self.release_if(h, id, || true).await
    }

    async fn release_if(
        &self,
        h: &dyn Hub,
        id: &str,
        needed: impl Fn() -> bool,
    ) -> Result<Outcome> {
        self.cleanup_attempt(h, async {
            let lane = self.lane.clone();
            let user = id.to_owned();
            let Some(writing) = self.slots.releasing_if(id, needed).await else {
                return Ok(Outcome::Kept);
            };
            let live = self.live.clone();
            let freed = self
                .blocking(writing, move || {
                    let _held = live.recovery(&user)?;
                    lane.release_owned(&user)
                })
                .await??;
            self.returned(id, freed);
            self.retire_lender(h, id).await;
            Ok(freed)
        })
        .await
    }

    /// Try again to free the kept checkouts, or only those of the place `only`. One that is
    /// not free stays for the next try.
    pub(super) async fn free_kept(&self, h: &dyn Hub, only: Option<&Place>) {
        let mut builds = self.kept.0.lock().unwrap().clone();
        builds.retain(|_, (place, _)| only.is_none_or(|only| only == place));
        // After restart an ended owner can sort before its ended readers.
        // Revisit it once if this pass released another build of its place.
        let mut lent = Vec::new();
        let mut freed = BTreeSet::new();
        for (id, (place, _)) in builds {
            match self.free_kept_build(h, &id).await {
                Outcome::Lent => lent.push((id, place)),
                Outcome::Freed => {
                    freed.insert(place);
                }
                Outcome::Kept => {}
            }
        }
        for (id, place) in lent {
            if freed.contains(&place) && self.kept.has(&id) {
                self.free_kept_build(h, &id).await;
            }
        }
        let all = only.is_none();
        let main = only
            .filter(|(_, task)| task.is_none())
            .map(|(repo, _)| repo.clone());
        let lane = self.lane.clone();
        // The shells are the next builder's too.
        if !all && main.is_none() || self.handed_over() {
            return;
        }
        let keep = all.then(|| {
            let mut ids = self.beside_builds();
            ids.extend(self.kept.0.lock().unwrap().keys().cloned());
            ids
        });
        let rest = self.cleanup_attempt(h, async {
            let writing = self
                .slots
                .releasing("shells")
                .await
                .context("shell cleanup busy")?;
            Ok(self
                .blocking(writing, move || {
                    let shells = lane.reclaim_shells(main.as_deref());
                    let commands = if all {
                        let ended = lane.exec.sweep_commands();
                        lane.look_new();
                        ended.err().map(|error| format!("{error:?}"))
                    } else {
                        None
                    };
                    let cleanup = keep.and_then(|ids| lane.exec.clean_older(&ids).err());
                    [
                        cleanup.map(|e| format!("{e:?}")),
                        shells.err().map(|error| error.to_string()),
                        commands,
                    ]
                })
                .await?)
        });
        let observed = match rest.await {
            Ok(warnings) => warnings.map(Some),
            // A failed attempt did not tell us whether the shell or command errors cleared.
            Err(error) => [Some(Some(error.to_string())), None, None],
        };
        let mut previous = self.cleanup_warnings.lock().unwrap();
        for (index, (activity, error)) in ["cleanup", "shells", "commands"]
            .into_iter()
            .zip(observed)
            .enumerate()
        {
            let Some(error) = error else {
                continue;
            };
            if !all || previous[index] != error {
                if let Some(error) = &error {
                    tracing::warn!(activity, %error, "cannot free all that ended");
                }
                if all {
                    previous[index] = error;
                }
            }
        }
    }

    /// Look at once whether this host can still make a new checkout, each time a command is
    /// kept as not proven gone, or no longer. The sign of life follows.
    pub(super) async fn follow_kept(&self) {
        let Some(mut kept) = self.lane.exec.kept_changes() else {
            return std::future::pending().await;
        };
        loop {
            let lane = self.lane.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || lane.look_new()).await {
                tracing::warn!(%error, "cannot look whether a new checkout can be made");
            }
            if kept.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    async fn free_kept_build(&self, h: &dyn Hub, id: &str) -> Outcome {
        let release = async {
            let outcome = self.release_if(h, id, || self.kept.has(id)).await?;
            if outcome == Outcome::Freed {
                self.clear_claim(h, id).await?;
                self.retire(id);
            }
            anyhow::Ok(outcome)
        };
        release.await.unwrap_or_else(|error| {
            tracing::warn!(%id, %error, "cannot free a kept checkout");
            Outcome::Kept
        })
    }

    /// The last reader may already have returned the tree while the owner
    /// was still publishing its result. Only change an ended record.
    pub(super) async fn keep(&self, h: &dyn Hub, r: &Value) {
        // The checkout that a moved build names is on its new host.
        if r["host"] != self.lane.cfg.host {
            return;
        }
        self.kept.add(r);
        if r["taking_tree"] == true
            && let Some(id) = r["id"].as_str()
        {
            self.retire_lender(h, id).await;
        }
    }

    pub(super) async fn retire_lender(&self, h: &dyn Hub, id: &str) {
        let Some(owner) = self.lane.returned_owner(id) else {
            return;
        };
        if self.kept.has(&owner) {
            if let Err(error) = self.clear_claim(h, &owner).await {
                tracing::warn!(%owner, %error, "cannot clear a returned gate checkout yet");
                return;
            }
        } else if self.active.lock().unwrap().contains_key(&owner) {
            // A pending owner still has to save its result. Its keep or
            // Active guard completes retirement, including on a fence.
            return;
        }
        // A sweep can lose its waiter even while the owner is publishing.
        // Keep the last reader in the drain through that recovery writer.
        while !self.retire(&owner) {
            if self.active.lock().unwrap().contains_key(&owner) && self.slots.build_writing(&owner)
            {
                // Only a stopped job retries its own writer in release_after_stop.
                return;
            }
            self.slots.writer_done(&owner).await;
        }
        // The owner's waiter may have been cancelled before it saw Lent.
        self.returned(&owner, Outcome::Freed);
    }

    /// Return false while a writer still needs the build's live file.
    fn retire(&self, id: &str) -> bool {
        let active = self.active.lock().unwrap();
        self.slots.without_writer(id, || {
            self.kept.0.lock().unwrap().remove(id);
            // A job that still states the result lets the build go itself.
            if !active.contains_key(id) {
                self.live.release(id);
                self.lane.retired(id);
            }
        })
    }

    async fn clear_claim(&self, h: &dyn Hub, id: &str) -> Result<()> {
        loop {
            let mut d = get(h, id).await?;
            // What it says of a checkout is of the one on its new host.
            if d.value["host"] != self.lane.cfg.host {
                return Ok(());
            }
            ensure!(
                !pending(&d.value),
                "cannot clear an active build's checkout"
            );
            if d.value
                .as_object_mut()
                .is_none_or(|r| r.remove("taking_tree").is_none())
            {
                return Ok(());
            }
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// The builds that have a checkout on this host, by tree's own list.
    async fn list_build_users(&self) -> Result<BTreeSet<String>> {
        let lane = self.lane.clone();
        tokio::task::spawn_blocking(move || lane.build_users()).await?
    }

    /// Hold the checkouts of the ended builds among `users`.
    async fn hold_listed(&self, h: &dyn Hub, users: BTreeSet<String>) -> Result<()> {
        for id in &users {
            // A shell is such a user too. It has no record.
            let Some(d) = h.doc_get(&key(id)).await? else {
                continue;
            };
            // A peer has a build that moved, but not the checkout that it had here.
            let here = d.value["host"] == self.lane.cfg.host;
            let moved = !here && had(&d.value, &self.lane.cfg.host);
            if (moved || here && !pending(&d.value))
                && !self.held_beside(id)
                && !self.active.lock().unwrap().contains_key(id)
            {
                self.kept.hold(&d.value);
                if moved {
                    self.forget_moved(h, id).await;
                }
            }
        }
        Ok(())
    }

    /// Free the checkouts whose user is an ended build, and those of shells that ended. A
    /// former builder can have taken such a one after this one had read the record. Those
    /// that are known are tried also where tree or the hub does not answer.
    pub(super) async fn free_left(&self, h: &dyn Hub) -> Result<()> {
        let held = async { self.hold_listed(h, self.list_build_users().await?).await };
        let held = held.await;
        self.free_kept(h, None).await;
        held
    }

    /// [`Worker::free_left`], and whether to do it again. No build starts before one of these
    /// has succeeded and the landings that were saved until then are looked at: a checkout can
    /// still be a former build's, and a place can be one that a former end removes.
    async fn look_at_checkouts(&self, h: &dyn Hub) -> bool {
        if self.looked("checkouts", self.free_left(h).await) {
            return true;
        }
        if self.slots.awaits_look() {
            self.slots.listed();
            if self.looked("landings", self.resume_landings(h).await) {
                return true;
            }
            self.lane.first_look_over();
            self.slots.looked();
            // Until here the removal of a place that another process still builds in was left
            // to its retry: a wait for that process would have held up every build.
            self.follows_from_now();
            self.left_changed();
        }
        false
    }

    pub(super) async fn kept_pause(&self, h: &dyn Hub) {
        let clock = h.clock();
        self.lane
            .cfg
            .waits
            .pause(clock.as_ref(), |w| w.kept_retry)
            .await;
    }

    pub(super) async fn retry_due(&self, h: &dyn Hub) {
        self.retry_landing.notified().await;
        let waits = &self.lane.cfg.waits;
        waits.pause(h.clock().as_ref(), |w| w.look_retry).await;
    }

    /// Read the waits again when it is time, and show a change. `shown` is what the hub
    /// has, `None` after a write that failed.
    async fn next_waits(
        &self,
        h: &dyn Hub,
        owner: i64,
        shown: &mut Option<Shown>,
        changes: &mut tokio::sync::watch::Receiver<Shown>,
        reread_from: &mut Time,
    ) {
        let cfg = &self.lane.cfg;
        let clock = h.clock();
        tokio::select! {
            () = cfg.waits.pause_since(clock.as_ref(), *reread_from, |w| w.reread) => {
                cfg.waits.reread();
                *reread_from = clock.now();
            }
            _ = changes.changed() => {}
        }
        let now = changes.borrow_and_update().clone();
        if shown.as_ref() == Some(&now) {
            return;
        }
        *shown = None;
        match post_waits(h, &cfg.host, owner, &now).await {
            Ok(()) => *shown = Some(now),
            Err(error) => tracing::warn!(%error, "cannot show the waits in force"),
        }
    }

    /// The epoch of the last owner by the remote's own marker. One that no epoch can follow
    /// is left out: the remote then refuses this start.
    async fn remote_epoch(&self) -> Result<Option<i64>> {
        let lane = self.lane.clone();
        let last = tokio::task::spawn_blocking(move || lane.exec.last_owner())
            .await?
            .map_err(|e| anyhow::anyhow!("cannot take over: {e:?}"))?;
        Ok(last
            .and_then(|locks| i64::try_from(locks).ok())
            .filter(|epoch| *epoch < i64::MAX))
    }

    pub async fn shutdown_remote(&self) {
        self.lane.disconnect().await;
    }
    pub async fn start(&self, h: Bus) -> Result<tokio::task::JoinHandle<Result<()>>> {
        self.check_identity(h.as_ref())?;
        let cfg = &self.lane.cfg;
        restore_waits(h.as_ref(), &cfg.host, &cfg.waits).await?;
        self.start_with_restored_waits(h).await
    }

    /// Start after the caller has restored the host baseline, before following any rules.
    pub(crate) async fn start_with_restored_waits(
        &self,
        h: Bus,
    ) -> Result<tokio::task::JoinHandle<Result<()>>> {
        self.check_identity(h.as_ref())?;
        *self.own.lock().unwrap() = Some(h.clone());
        // Before the first command, and before anything here is ended or freed.
        let beside = self.look_beside(h.as_ref()).await?;
        let owner = owner_doc(&self.lane.cfg.host);
        let known = match h.doc_get(&owner).await? {
            Some(_) => None,
            None => self.remote_epoch().await?,
        };
        let (epoch, generation) = claim(h.as_ref(), &owner, known).await?;
        self.generation
            .store(generation, std::sync::atomic::Ordering::SeqCst);
        let lane = self.lane.clone();
        let gone = beside.gone();
        tokio::task::spawn_blocking(move || {
            let take_over = || {
                lane.exec.set_owner(i128::from(epoch), generation)?;
                // A process that has just been killed can still hold the records of its
                // commands. The takeover would leave those alone.
                for owner in gone {
                    lane.exec.end_left(owner)?;
                }
                lane.exec.take_over(&Cancel::default())
            };
            take_over().map_err(|e| anyhow::anyhow!("cannot take over: {e:?}"))
        })
        .await??;
        self.forget_gone(&beside);
        let mut ownership = h.doc_watch(&owner).await?;
        ensure!(
            h.doc_get(&owner)
                .await?
                .is_some_and(|d| d.revision.0 == generation),
            "successor took over"
        );
        // Only a start that has taken over shows its waits: the next one may restore them.
        let mut wait_changes = self.lane.cfg.waits.changes();
        let first = wait_changes.borrow_and_update().clone();
        post_waits(h.as_ref(), &self.lane.cfg.host, epoch, &first).await?;
        let mut shown = Some(first);
        let mut artifacts = if h.host().is_some() {
            h.doc_watch(landing::WAKE).await?
        } else {
            futures::stream::pending().boxed()
        };
        alive::drop_old(h.as_ref(), &self.lane.cfg.host).await?;
        let mut late = h.doc_watch(&late_doc(&self.lane.cfg.host)).await?;
        // Tree can take minutes for its list, so the start does not wait for it: requests are
        // taken meanwhile (hgl-ai#6569). The builds wait until the checkouts that ended ones
        // left are freed (hgl-ai#5257).
        self.slots.await_look();
        self.lane.await_first_look();
        self.settle_runs(h.clone()).await?;
        self.signs.lock().await.owner = epoch;
        self.shows.send_replace(Some(epoch));
        let worker = self.clone();
        Ok(tokio::spawn(async move {
            let fence = async {
                while let Some(changed) = ownership.next().await {
                    if changed?.revision.0 != generation {
                        worker.fence();
                        bail!("successor took over")
                    }
                }
                bail!("lost ownership")
            };
            let joins = async {
                let mut look = Look {
                    queue: false,
                    checkouts: worker.look_at_checkouts(h.as_ref()).await,
                };
                loop {
                    tokio::select! {
                        change = late.next() => { change.context("lost queue watch")??; look = Look::ALL; }
                        change = artifacts.next() => { change.context("lost artifact watch")??; }
                        _ = worker.retry_due(h.as_ref()) => {}
                    }
                    // KV watches can coalesce updates. Each is a hint to
                    // reconcile all pending joins, including other tasks.
                    if h.host().is_some() {
                        worker.take_claims(h.clone()).await?;
                    }
                    if look.queue {
                        let moved = worker.stop_moved(h.as_ref()).await;
                        let superseded = worker.stop_superseded(h.as_ref()).await;
                        let adopted = worker.adopt(&h).await;
                        let queue = moved.and(superseded).and(adopted);
                        look.queue = worker.looked("queue", queue);
                    }
                    if look.checkouts {
                        look.checkouts = worker.look_at_checkouts(h.as_ref()).await;
                    }
                    worker.look_at_landings(h.as_ref()).await;
                }
            };
            let landings = async {
                loop {
                    worker.landing_saved.notified().await;
                    worker.remove_saved(h.as_ref()).await;
                }
            };
            let kept = async {
                loop {
                    worker.kept_pause(h.as_ref()).await;
                    worker.free_kept(h.as_ref(), None).await;
                    // A missed decision need not cause any queue or artifact write here.
                    // Search even if the opening itself appeared after the first look.
                    worker.looked("task ends", worker.discover_ends(h.as_ref()).await);
                }
            };
            let waits = async {
                let mut reread_from = h.clock().now();
                loop {
                    worker
                        .next_waits(
                            h.as_ref(),
                            epoch,
                            &mut shown,
                            &mut wait_changes,
                            &mut reread_from,
                        )
                        .await;
                }
            };
            tokio::select! {
                result = fence => result,
                result = joins => result,
                () = landings => unreachable!("the owner follows new landings for ever"),
                result = worker.follow_beside(&h, beside) => result,
                () = waits => unreachable!("the waits are read for ever"),
                () = worker.look_at_claims(&h) => unreachable!("the claims are looked at for ever"),
                () = worker.follow_programs(&h) => unreachable!("the programs are kept for ever"),
                () = worker.follow_left(h.as_ref()) => unreachable!("the left places are looked at for ever"),
                () = worker.watch_claims(&h) => unreachable!("their ages are watched for ever"),
                () = kept => unreachable!("the kept checkouts are retried for ever"),
                () = worker.follow_final_progress(h.as_ref()) => unreachable!("final progress is retried for ever"),
                () = worker.tell_faults(h.as_ref()) => unreachable!("faults are told for ever"),
                () = worker.follow_packs(h.as_ref())=>unreachable!("reservations are checked for ever"),
                () = worker.follow_kept() => unreachable!("the kept commands are followed for ever"),
                () = worker.beats(h.as_ref()) => unreachable!("the beats go on for ever"),
                () = worker.follow_absent(&h) => unreachable!("the others are watched for ever"),
                () = worker.follow_fences(&h) => unreachable!("the fenced releases are watched for ever"),
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::{Clock as _, hub::memory::MemoryHub};

    const OWNER: &str = "doc.builder.owner.host-a";

    async fn claim(h: &dyn Hub, name: &str) -> Result<(i64, u64)> {
        super::claim(h, name, None).await
    }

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

        // The hub was rebuilt while the clock was behind the remote's last marker.
        let doc = h.doc_get(OWNER).await.unwrap().unwrap();
        h.doc_delete(OWNER, doc.revision).await.unwrap();
        let ahead = third + 7_200_000_000_000;
        let (rebuilt, _) = super::claim(&h, OWNER, Some(ahead)).await.unwrap();
        assert_eq!(rebuilt, ahead + 1);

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
    async fn effective_rules_without_a_host_baseline_are_not_restored() {
        let (memory, _) = MemoryHub::scripted();
        let h = memory.connect("builder");
        let dir = tempfile::tempdir().unwrap();
        let live = Live::of(dir.path().join("missing.toml"));
        let mut last = Shown::default();
        last.in_force.standby_return = std::time::Duration::from_secs(45);
        post_waits(&h, "host-a", 1, &last).await.unwrap();

        restore_waits(&h, "host-a", &live).await.unwrap();
        assert_eq!(live.get(), crate::waits::Waits::default());
        assert!(live.shown().host_file.is_none());
    }

    #[tokio::test]
    async fn a_standby_has_the_last_good_waits_and_takes_up_a_change() {
        let (memory, clock) = MemoryHub::scripted();
        let h = memory.connect("builder");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let set = |wait: &str| {
            let table = format!("[builder.waits]\nstandby_return = '{wait}'\n");
            std::fs::write(&file, table).unwrap();
        };
        let mut last = Shown::default();
        last.in_force.standby_return = std::time::Duration::from_secs(9);
        last.host_file = Some(last.in_force.clone());
        last.in_force.standby_return = std::time::Duration::from_secs(45);
        post_waits(&h, "host-a", 1, &last).await.unwrap();
        let posted = h.doc_get(&waits_doc("host-a")).await.unwrap().unwrap();

        set("0s");
        let live = Live::of(file.clone());
        restore_waits(&h, "host-a", &live).await.unwrap();
        assert_eq!(live.get().standby_return.as_secs(), 9);
        let mut changes = live.changes();
        let mut following = std::pin::pin!(follow_waits(&clock, &live));
        assert!(futures::poll!(&mut following).is_pending());
        set("7s");
        clock.advance(chrono::Duration::seconds(30));
        tokio::select! {
            () = &mut following => unreachable!("the waits are followed for ever"),
            changed = changes.changed() => changed.unwrap(),
        }
        assert_eq!(live.get().standby_return.as_secs(), 7);
        let now = h.doc_get(&waits_doc("host-a")).await.unwrap().unwrap();
        assert_eq!(now.revision, posted.revision);
    }

    #[tokio::test]
    async fn a_displaced_start_does_not_change_the_shown_waits() {
        let (memory, _clock) = MemoryHub::scripted();
        let h = memory.connect("builder");
        let shown = |refused: &str| Shown {
            refused: Some(refused.into()),
            ..Default::default()
        };
        let has = async |refused: &str| {
            let doc = h.doc_get(&waits_doc("host-a")).await.unwrap().unwrap();
            assert_eq!(doc.value["refused"], refused);
        };
        let (old, _) = claim(&h, OWNER).await.unwrap();
        post_waits(&h, "host-a", old, &shown("old")).await.unwrap();
        let (new, _) = claim(&h, OWNER).await.unwrap();
        // Its predecessor is the owner until it shows its own.
        post_waits(&h, "host-a", old, &shown("old again"))
            .await
            .unwrap();
        has("old again").await;
        for text in ["new", "new again"] {
            post_waits(&h, "host-a", new, &shown(text)).await.unwrap();
        }
        post_waits(&h, "host-a", old, &shown("old"))
            .await
            .unwrap_err();
        has("new again").await;

        // A displaced write that raced the successor's does not win either.
        let (last, _) = claim(&h, OWNER).await.unwrap();
        let gate = memory.gate(&format!("put:{}", waits_doc("host-a")));
        let successor = async {
            gate.reached().await;
            post_waits(&h, "host-a", last, &shown("last"))
                .await
                .unwrap();
            gate.open();
        };
        let late = shown("late");
        let (late, ()) = tokio::join!(post_waits(&h, "host-a", new, &late), successor);
        late.unwrap_err();
        has("last").await;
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
