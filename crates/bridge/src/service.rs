//! Host-level duties: heartbeat (§9), the seat leases' refresh, the `assign` gate (ROLE-18, ROLE-19), the daily
//! report of stale trees and disk use (PROTO-15), and the cleanup receipt's text.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use hgl_ai_proto::{BridgeInstance, HostRecord, Kind, Note, Seat, SeatRecord, TaskKey};
use hgl_ai_tree::clean::Clean;
use hgl_ai_tree::stale::{self, human_age, human_bytes};
use hgl_ai_tree::{IsClosed, Removed};
use tokio::sync::watch;

use crate::bus::{BusApi, LeaseApi};
use crate::disk::GB;
use crate::disk_alert::{AlertState, DiskLevel};
use crate::lock::FileLock;
use crate::{Bridge, FETCH_STOP_TIMEOUT, Gate, RunState, down, lock};
use hgl_ai_bus::power::{PowerEvent, Presence, ServiceRecord};

impl<B: BusApi> Bridge<B> {
    /// Notes about the host come from the host label (a valid seat name, served by no one).
    fn host_seat(&self) -> Seat {
        Seat::new(self.cfg.host.clone()).unwrap_or_else(|_| Seat::broadcast())
    }

    fn free_gb(&self) -> Option<u64> {
        match self.deps.disk.free_bytes(self.trees.layout().root()) {
            Ok(b) => Some(b / GB),
            Err(e) => {
                tracing::warn!("free space of work_root: {e}");
                None
            }
        }
    }

    /// The gate for notes that make a new tree (ROLE-18, ROLE-19), telling the controller
    /// when it changes.
    pub(crate) async fn gate_check(&self) -> Gate {
        let mode = self.bus.state_get("mode").await.ok().flatten();
        let free = self.free_gb();
        let min = self.cfg.limits.min_free_gb;
        // Low disk first: it holds every new tree, drain only `assign` notes, so drain must
        // not hide it.
        let g = if free.is_some_and(|f| f < min) {
            Gate::LowDisk
        } else if mode.as_deref().map(str::trim) == Some("drain") {
            Gate::Drain
        } else {
            Gate::Open
        };
        let changed = {
            let mut last = lock(&self.gate);
            std::mem::replace(&mut *last, g) != g
        };
        if changed {
            let host = &self.cfg.host;
            let body = match g {
                Gate::Drain => format!(
                    "[bridge] {host}: mode is drain; not taking `assign` notes (held until it opens)."
                ),
                Gate::LowDisk => format!(
                    "[bridge] {host}: work_root has {} GB free, below min_free_gb {min}; making no new tree (`assign`, `review`, a moved task's tree; held until it opens).",
                    free.unwrap_or(0)
                ),
                Gate::Open => format!("[bridge] {host}: taking new work again."),
            };
            tracing::info!(?g, "assign gate changed");
            self.tell(&self.host_seat(), Kind::Note, None, body).await;
        }
        g
    }

    /// The controller's low-disk alert (hgl-ai#538, PROTO-26 rule 11): per level (ok, low
    /// below twice `min_free_gb`, critical below it), on every change, again at most every
    /// [`Options::disk_alert_every`](crate::Options) while a low level holds, and one `ok`
    /// on recovery.
    /// It names the largest directories, measured off the heartbeat. The alert is recorded
    /// ([`crate::disk_alert`]) before it is sent and stays pending until the hub takes it:
    /// a failed send is tried again at the next beat, a restart sends the same note.
    ///
    /// The pass runs off the beat; its handle (`None`: no pass started) lets a test wait for
    /// exactly that pass.
    pub(crate) fn disk_watch(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        let min = self.cfg.limits.min_free_gb;
        // No reading, no alert: an unknown is neither low nor clear.
        let free = self.free_gb().filter(|_| min > 0)?;
        if self
            .disk_sending
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return None;
        }
        let me = self.clone();
        Some(tokio::spawn(async move {
            me.disk_alert_once(free, min).await;
            me.disk_sending
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }))
    }

    fn disk_alert_state(&self) -> Option<std::sync::MutexGuard<'_, Option<AlertState>>> {
        let mut st = lock(&self.disk_alert);
        if st.is_none() {
            let data = match self.cfg.data_dir() {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!("disk alert state: {e}");
                    return None;
                }
            };
            *st = Some(AlertState::load(
                data.join("bridge").join("disk-alert.json"),
            ));
        }
        Some(st)
    }

    async fn disk_alert_once(&self, free: u64, min: u64) {
        let now = chrono::Utc::now();
        let level = crate::disk_alert::level(free, min);
        let pending = {
            let Some(mut guard) = self.disk_alert_state() else {
                return;
            };
            let st = guard.as_mut().expect("loaded");
            // A write that failed before (rule 12): tried again, whatever the level.
            if st.dirty {
                st.save();
            }
            match &st.pending {
                Some(p) => Some(p.note.clone()),
                None if st.due(level, now.timestamp(), self.opts.disk_alert_every) => None,
                None => return,
            }
        };
        let note = match pending {
            Some(n) => n,
            None => {
                let body = self.disk_alert_body(level, free, min).await;
                let to = match self.cfg.controller() {
                    Ok(s) => s,
                    Err(e) => return tracing::warn!("disk alert not sent: {e}"),
                };
                let mut n = Note::new(self.host_seat(), to, Kind::Note, body);
                n.created_at = hgl_ai_proto::utc_stamp(now);
                let Some(mut guard) = self.disk_alert_state() else {
                    return;
                };
                let st = guard.as_mut().expect("loaded");
                st.pending = Some(crate::disk_alert::Pending {
                    level,
                    note: n.clone(),
                });
                // Recorded first: a stop before the send leaves it to send.
                st.save();
                n
            }
        };
        match self.bus.send(&note).await {
            Ok(()) => {
                let Some(mut guard) = self.disk_alert_state() else {
                    return;
                };
                let st = guard.as_mut().expect("loaded");
                if st.pending.as_ref().is_some_and(|p| p.note == note) {
                    st.delivered(now.timestamp());
                    st.save();
                }
            }
            Err(e) => {
                tracing::warn!("disk alert to the controller: {e}; tried again at the next beat")
            }
        }
    }

    async fn disk_alert_body(&self, level: Option<DiskLevel>, free: u64, min: u64) -> String {
        let host = &self.cfg.host;
        let Some(l) = level else {
            return format!(
                "[bridge] {host}: disk clear, {free} GB free under work_root (min_free_gb {min})."
            );
        };
        let root = self.trees.layout().root().to_path_buf();
        let budget_gb = self.cfg.limits.target_budget_gb;
        let budget = budget_gb.saturating_mul(crate::disk::GB);
        let (largest, over_budget) = tokio::task::spawn_blocking(move || {
            (
                crate::disk_alert::largest(&root, crate::disk_alert::LARGEST),
                crate::disk_alert::over_budget(&root, budget, crate::disk_alert::LARGEST),
            )
        })
        .await
        .unwrap_or_default();
        let what = match l {
            DiskLevel::Critical => format!(
                "disk critical, {free} GB free under work_root, under min_free_gb {min}: no new tree until it clears"
            ),
            DiskLevel::Low => {
                format!("disk low, {free} GB free under work_root, under twice min_free_gb {min}")
            }
        };
        format!(
            "[bridge] {host}: {what}. Largest under work_root: {}. Build output over {budget_gb} GB: {}. (hgl-ai#538)",
            crate::disk_alert::render_largest(&largest),
            crate::disk_alert::render_largest(&over_budget)
        )
    }

    /// Write this bridge's heartbeat with the seats it serves now (§9).
    pub(crate) async fn beat(&self, control: &watch::Receiver<RunState>) {
        let state = *control.borrow();
        if let Err(e) = self
            .write_presence(Some(state), PowerEvent::Heartbeat)
            .await
        {
            tracing::warn!("heartbeat: {e}");
        }
    }

    pub(crate) fn power_id(&self) -> &str {
        self.instance
            .rsplit('.')
            .next()
            .expect("bridge incarnation")
    }

    /// The platform hook quiesces children before Sleep and resumes only on Awake.
    pub async fn power_event(&self, event: PowerEvent) -> hgl_ai_bus::Result<hgl_ai_proto::Power> {
        self.write_presence(None, event).await
    }

    async fn write_presence(
        &self,
        state: Option<RunState>,
        event: PowerEvent,
    ) -> hgl_ai_bus::Result<hgl_ai_proto::Power> {
        let mut drain = self.heartbeat.lock().await;
        let updated_at = hgl_ai_proto::utc_now_stamp();
        match state {
            Some(RunState::Serving) => *drain = None,
            Some(state) => {
                let (_, upgrading) = drain.get_or_insert_with(|| (updated_at.clone(), false));
                *upgrading = matches!(state, RunState::Handover(_));
            }
            None => {}
        }
        let seats: Vec<SeatRecord> = {
            let served = lock(&self.served);
            served
                .values()
                .filter_map(|s| {
                    let r = self.cfg.resolve(&s.current().1).ok()?;
                    Some(SeatRecord {
                        profile: r.profile.clone(),
                        seat: s.name().clone(),
                        role: s.cfg.role,
                        runtime: r.runtime,
                        family: r.family,
                        model: r.model,
                        effort: r.effort,
                        turn: lock(&s.turn).as_ref().map(|(_, t)| t.clone()),
                        held: lock(&s.held).clone(),
                    })
                })
                .collect()
        };
        let free = self.free_gb();
        let rec = HostRecord {
            policy: self.cfg.node_policy(),
            power: Default::default(),
            host: self.cfg.host.clone(),
            bridge: Some(BridgeInstance {
                id: self.instance.clone(),
                pid: std::process::id(),
                upgrading: drain.as_ref().is_some_and(|(_, upgrading)| *upgrading),
                draining_since: drain.as_ref().map(|(since, _)| since.clone()),
            }),
            seats,
            memcap_gb: self.cfg.limits.memcap_gb,
            work_root_free_gb: free.unwrap_or(0),
            min_free_gb: Some(self.cfg.limits.min_free_gb),
            free_measured: free.is_some(),
            updated_at,
            accounts_capable: true,
        };
        let publish = async {
            if !self.cfg.power.can_sleep {
                if rec.policy.main_node {
                    self.bus.main_event(&rec, event).await?;
                }
                self.bus.host_put(&rec).await?;
                return Ok(hgl_ai_proto::Power::Awake);
            }
            if *self.power_lost.borrow() {
                return Err(hgl_ai_bus::BusError::LeaseLost {
                    name: "bridge power".into(),
                });
            }
            let leases = self.leases.lock().await;
            let claims = rec
                .seats
                .iter()
                .map(|s| {
                    leases.get(&s.seat).map(|l| l.lease.claim()).ok_or_else(|| {
                        hgl_ai_bus::BusError::LeaseLost {
                            name: hgl_ai_proto::seat_lock_key(&s.seat),
                        }
                    })
                })
                .collect::<hgl_ai_bus::Result<_>>()?;
            let next = Presence {
                member: ServiceRecord::Bridge(rec),
                claims,
                grace_secs: self.cfg.power.grace()?.as_secs() as i64,
                power: Default::default(),
                released: false,
                recovery: None,
                jobs: vec![],
            };
            let result = self.bus.power_event(self.power_id(), next, event).await;
            self.power_awake
                .send_replace(result.as_ref().is_ok_and(|p| p.awake()));
            if matches!(result, Err(hgl_ai_bus::BusError::LeaseLost { .. })) {
                self.power_lost.send_replace(true);
                for held in leases.values() {
                    held.seat.lost.send_replace(true);
                }
            }
            result
        };
        tokio::time::timeout(FETCH_STOP_TIMEOUT, publish)
            .await
            .map_err(|_| hgl_ai_bus::BusError::Nats("heartbeat timed out".into()))?
    }

    pub(crate) async fn heartbeat_loop(
        self: Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
        mut control: watch::Receiver<RunState>,
    ) {
        let mut control_open = true;
        loop {
            self.beat(&control).await;
            if *control.borrow() == RunState::Serving {
                self.gate_check().await;
                // Off the beat: not waited for.
                let _ = self.disk_watch();
            }
            tokio::select! {
                _ = tokio::time::sleep(self.opts.heartbeat_every) => {}
                // A turn started or ended: say so now, not at the next beat.
                _ = self.beat_now.notified() => {}
                r = control.changed(), if control_open => control_open = r.is_ok(),
                _ = down(&mut shutdown) => return,
            }
        }
    }

    /// Reap only instances of this machine that have exited. Other machines can
    /// use the same process IDs, and an outgoing bridge may still hold a busy seat.
    pub(crate) async fn retire_dead_heartbeats(&self) {
        let cleanup = async {
            let hosts = self.bus.hosts().await?;
            let dead = hosts.iter().filter(|h| {
                h.host == self.cfg.host
                    && h.bridge.as_ref().is_some_and(|b| {
                        b.pid > 0
                            && b.id
                                .split_once('.')
                                .is_some_and(|(machine, _)| machine == self.host_id)
                            && !crate::holder::process_alive(b.pid)
                    })
            });
            futures::future::try_join_all(dead.map(|record| self.bus.host_del_if_unchanged(record)))
                .await
                .map(drop)
        };
        match tokio::time::timeout(FETCH_STOP_TIMEOUT, cleanup).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => tracing::warn!("could not retire stale bridge heartbeats"),
            Err(_) => tracing::warn!("timed out retiring stale bridge heartbeats"),
        }
    }

    /// The seat leases' refresh, on its own: other hub calls that hang in a partition do
    /// not delay it past its deadline (PROTO-6).
    pub(crate) async fn lease_loop(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        loop {
            self.refresh_leases().await;
            tokio::select! {
                _ = tokio::time::sleep(self.lease_every()) => {}
                _ = down(&mut shutdown) => return,
            }
        }
    }

    pub(crate) async fn report_loop(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        loop {
            let stopped = shutdown.clone();
            tokio::select! {
                biased;
                _ = down(&mut shutdown) => return,
                _ = self.report(Some(stopped)) => {}
            }
            tokio::select! {
                _ = tokio::time::sleep(self.opts.report_every) => {}
                _ = down(&mut shutdown) => return,
            }
        }
    }

    /// The registry lock of the tree `key` (hgl-ai#58). Locks no one holds or waits for are
    /// dropped here.
    pub(crate) async fn registry_lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let m = {
            let mut reg = lock(&self.registry);
            reg.retain(|_, m| Arc::strong_count(m) > 1);
            reg.entry(key.to_string()).or_default().clone()
        };
        m.lock_owned().await
    }

    /// Measure the trees, refresh their records, and post the stale ones and disk use.
    pub(crate) async fn report(&self, stopped: Option<watch::Receiver<bool>>) {
        let hold_read = self.bus.state_get("hold").await;
        let hold = hold_read.as_ref().ok().cloned().flatten();
        let trees = self.trees.clone();
        let closed: Arc<dyn IsClosed + Send + Sync> = if hold.is_some() {
            Arc::new(stale::Unknown)
        } else {
            self.deps.closed.clone()
        };
        let after = self.cfg.stale_after();
        let job = tokio::task::spawn_blocking(move || {
            let list = trees.list()?;
            let records: Vec<_> = list.iter().map(|t| t.record.clone()).collect();
            let is_closed = |repo: &str, issue, pr| {
                if stopped.as_ref().is_some_and(|stop| *stop.borrow()) {
                    return None;
                }
                closed.is_closed(repo, issue, pr)
            };
            let stale = stale::stale(&records, chrono::Utc::now(), after, &is_closed);
            let used = hgl_ai_tree::dir_size(trees.layout().root());
            Ok::<_, hgl_ai_tree::TreeError>((list, stale, used))
        });
        let (list, stale, used) = match job.await {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => return tracing::warn!("listing trees: {e}"),
            Err(e) => return tracing::warn!("listing trees: {e}"),
        };
        // A merge, not a put: a turn may have registered a fresher record since the
        // listing (hgl-ai#51). Only while the listed tree is still there, checked and
        // written under its registry lock: a removal since the listing has deregistered
        // it, or does after this write (hgl-ai#58).
        for t in list.iter().filter(|t| t.file.is_some()) {
            let key = t.record.key();
            let _reg = self.registry_lock(&key).await;
            let _file_lock =
                match crate::lock::FileLock::registry(self.trees.layout().root(), &key).await {
                    Ok(held) => held,
                    Err(e) => {
                        tracing::warn!(%key, "locking registry: {e}");
                        continue;
                    }
                };
            if !still_there(t) {
                tracing::info!(key = %t.record.key(), "removed since the listing; not registered");
                continue;
            }
            let Ok(f) = hgl_ai_tree::read_task(&t.dir) else {
                continue;
            };
            let current = self.trees.record(&t.dir, &f, t.record.size_bytes);
            if let Err(e) = self.bus.tree_merge(&current).await {
                tracing::warn!(key = %t.record.key(), "registering: {e}");
            }
        }
        let host = &self.cfg.host;
        let mut body = format!(
            "[bridge] {host}: work_root uses {}, {} GB free (min {}); {} trees.\n",
            human_bytes(used),
            self.free_gb().map_or("?".into(), |f| f.to_string()),
            self.cfg.limits.min_free_gb,
            list.len()
        );
        if stale.is_empty() {
            body.push_str("Stale: none.\n");
        } else {
            let _ = writeln!(
                body,
                "Stale (older than {} or closed{}):",
                self.cfg.limits.stale_after,
                if hold.is_some() {
                    "; closed-ness not checked during the hold"
                } else {
                    ""
                }
            );
            for s in &stale {
                let _ = writeln!(
                    body,
                    "- {} age {} size {} {} {}",
                    s.record.key(),
                    s.age.map(human_age).unwrap_or_else(|| "?".into()),
                    human_bytes(s.record.size_bytes),
                    s.reason(),
                    s.record.path
                );
            }
        }
        // The reclaim pass of build output (PROTO-27): each listed task directory, judged
        // under its own turn lock.
        let mode = self.cfg.limits.reclaim;
        if mode != hgl_ai_config::Reclaim::Off {
            let layout = self.trees.layout().clone();
            let budget = self.cfg.limits.target_budget_gb.saturating_mul(GB);
            let trees: Vec<_> = list
                .iter()
                .map(|t| (t.dir.clone(), t.file.clone()))
                .collect();
            let pass = tokio::task::spawn_blocking(move || {
                crate::reclaim::reclaim(&layout, &trees, budget, mode, std::time::SystemTime::now())
            })
            .await;
            match pass {
                Ok(r) => {
                    let _ = writeln!(
                        body,
                        "Reclaim of build output over {} GB ({}):",
                        self.cfg.limits.target_budget_gb,
                        if r.dry_run { "dry run" } else { "on" }
                    );
                    body.push_str(&r.render());
                }
                Err(e) => tracing::warn!("the reclaim pass: {e}"),
            }
        }
        if hold.is_some() {
            body.push_str("Clean removal: not run during the hold.\n");
        } else if hold_read.is_err() {
            // Removal needs a known answer: no hold.
            body.push_str("Clean removal: not run; the hold could not be read.\n");
        } else {
            self.remove_clean(&list, &mut body).await;
        }
        self.tell(&self.host_seat(), Kind::Note, None, body).await;
    }

    /// The clean-only removal (hgl-ai#538, PROTO-25): each listed tree of a seat this bridge
    /// serves, judged and removed under its turn lock, taken as it is
    /// ([`FileLock::existing_turn`]) and held by the blocking jobs themselves until the
    /// directory is gone; [`hgl_ai_tree::Trees::remove_if_clean`] decides. A directory whose
    /// clean removal stopped (its record in place of `task.json`) is resumed through the same
    /// gates ([`hgl_ai_tree::Trees::resume_clean`]). Only once the checkout is gone is the
    /// tree deregistered, and only while the registry holds its record; then the directory
    /// goes ([`hgl_ai_tree::Trees::finish_removal`]). Any lock or read failure keeps it.
    pub(crate) async fn remove_clean(&self, list: &[hgl_ai_tree::LocalTree], body: &mut String) {
        let served: Vec<Seat> = lock(&self.served).keys().cloned().collect();
        let (mut removed, mut kept) = (Vec::new(), Vec::new());
        for t in list.iter().filter(|t| served.contains(&t.record.seat)) {
            let key = t.record.key();
            let stopped = t.file.is_none();
            if stopped
                && std::fs::symlink_metadata(t.dir.join(hgl_ai_tree::clean::CLEANING_FILE)).is_err()
            {
                continue;
            }
            let guard = match FileLock::existing_turn(&t.dir.join(crate::lock::TURN_LOCK)) {
                Ok(Some(g)) => g,
                Ok(None) => continue,
                Err(e) => {
                    kept.push(format!("- {key}: turn lock: {e}"));
                    continue;
                }
            };
            let (trees, pr, dir, listed) = (
                self.trees.clone(),
                self.deps.pr.clone(),
                t.dir.clone(),
                t.file.clone(),
            );
            // The guard moves into the job: a cancelled report cannot release it while the
            // removal runs.
            let res = tokio::task::spawn_blocking(move || {
                let r = match &listed {
                    Some(l) => trees.remove_if_clean(&dir, l, pr.as_ref()),
                    None => trees.resume_clean(&dir, pr.as_ref()),
                };
                (guard, r)
            })
            .await;
            let (guard, rm, record) = match res {
                Ok((g, Ok(Clean::Removed(rm, record)))) => (g, rm, record),
                Ok((_, Ok(Clean::Kept(why)))) => {
                    kept.push(format!("- {key}: {why}"));
                    continue;
                }
                Ok((_, Err(e))) => {
                    kept.push(format!("- {key}: {e}"));
                    continue;
                }
                Err(e) => {
                    kept.push(format!("- {key}: {e}"));
                    continue;
                }
            };
            // The record removed is this directory's own (its key the listed one).
            let rec = self.trees.record(&t.dir, &record, 0);
            if rec.key() != key {
                kept.push(format!("- {key}: removed; its record names {}", rec.key()));
                continue;
            }
            // Deregistered only while the registry holds this tree's record: a tree made
            // anew at the key keeps its own. A failure leaves the record and the directory
            // for the next pass.
            let _reg = self.registry_lock(&key).await;
            let _file_lock =
                match crate::lock::FileLock::registry(self.trees.layout().root(), &key).await {
                    Ok(held) => held,
                    Err(e) => {
                        kept.push(format!("- {key}: removed; locking its registry entry: {e}"));
                        continue;
                    }
                };
            if let Err(e) = self.bus.tree_del_of(&rec).await {
                kept.push(format!("- {key}: removed; still registered: {e}"));
                continue;
            }
            let (trees, dir) = (self.trees.clone(), t.dir.clone());
            let res = tokio::task::spawn_blocking(move || {
                let r = trees.finish_removal(&dir, &record);
                drop(guard);
                r
            })
            .await;
            match res {
                Ok(Ok(None)) => removed.push(format!("- {key} ({})", human_bytes(rm.freed_bytes))),
                Ok(Ok(Some(why))) => kept.push(format!("- {key}: removed; {why}")),
                Ok(Err(e)) => kept.push(format!("- {key}: finishing the removal: {e}")),
                Err(e) => kept.push(format!("- {key}: finishing the removal: {e}")),
            }
        }
        if !removed.is_empty() {
            let _ = writeln!(body, "Removed, merged and clean:\n{}", removed.join("\n"));
        }
        if !kept.is_empty() {
            let _ = writeln!(body, "Kept:\n{}", kept.join("\n"));
        }
    }
}

/// Whether the listed tree is still the one on disk: its `task.json` is there and names
/// the same tree (`seq`, `created_at`), not one made anew at its path since.
fn still_there(t: &hgl_ai_tree::LocalTree) -> bool {
    let Some(listed) = &t.file else { return false };
    hgl_ai_tree::read_task(&t.dir)
        .is_ok_and(|f| (f.seq, &f.created_at) == (listed.seq, &listed.created_at))
}

/// The `done` cleanup receipt (PROTO-14).
#[allow(clippy::too_many_arguments)]
pub(crate) fn cleanup_body(
    host: &str,
    seat: &Seat,
    note: &Note,
    task: &TaskKey,
    removed: &[Removed],
    stopped: bool,
    errors: &[String],
    root: &Path,
) -> String {
    let mut s = format!(
        "[bridge] Cleanup: {}#{} on {host}/{seat} after `{}`: ",
        task.repo, task.issue, note.kind
    );
    if removed.is_empty() {
        s.push_str("no tree removed");
    } else {
        let names: Vec<String> = removed
            .iter()
            .map(|r| {
                r.dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .collect();
        let freed: u64 = removed.iter().map(|r| r.freed_bytes).sum();
        let _ = write!(
            s,
            "removed {}, freed {}",
            names.join(", "),
            human_bytes(freed)
        );
        let branches: Vec<&str> = removed
            .iter()
            .filter_map(|r| r.local_branch.as_deref())
            .collect();
        if !branches.is_empty() {
            let _ = write!(s, ", deleted local branch {}", branches.join(", "));
        }
        let salvage: Vec<String> = removed
            .iter()
            .filter_map(|r| r.salvage.as_ref())
            .map(|p| p.strip_prefix(root).unwrap_or(p).display().to_string())
            .collect();
        if salvage.is_empty() {
            s.push_str("; salvage: none");
        } else {
            let _ = write!(s, "; salvage: {} (under work_root)", salvage.join(", "));
        }
    }
    if stopped {
        s.push_str("; stopped the running turn");
    }
    if !errors.is_empty() {
        let _ = write!(s, "; errors: {}", errors.join("; "));
    }
    s.push('.');
    s
}
