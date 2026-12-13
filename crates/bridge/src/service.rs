//! Host-level duties: heartbeat (§9), the seat leases' refresh, the `assign` gate (ROLE-18, ROLE-19), the daily
//! report of stale trees and disk use (PROTO-15), and the cleanup receipt's text.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use hgl_ai_proto::render::human_bytes;
use hgl_ai_proto::task_tree::Removed;
use hgl_ai_proto::{BridgeInstance, HostRecord, Kind, Note, Seat, SeatRecord, TaskKey};
use tokio::sync::watch;

use crate::bus::{BusApi, LeaseApi};
use crate::disk::GB;
use crate::{Bridge, FETCH_STOP_TIMEOUT, Gate, RunState, down, lock};
use hgl_ai_bus::power::{PowerEvent, Presence, ServiceRecord};

impl<B: BusApi> Bridge<B> {
    /// Notes about the host come from the host label (a valid seat name, served by no one).
    pub fn host_seat(&self) -> Seat {
        Seat::new(self.cfg.host.clone()).unwrap_or_else(|_| Seat::broadcast())
    }

    pub fn free_gb(&self) -> Option<u64> {
        match self.disk.free_bytes(self.roles.work_root()) {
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

    /// Give the host watcher this heartbeat's disk reading.
    pub(crate) fn disk_watch(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        self.roles.disk_watch(self)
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
                        activity: {
                            let mut activity = lock(&s.activity);
                            activity.serving(chrono::Utc::now());
                            activity.advertise()
                        },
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
            seat_builds: Some(hgl_ai_proto::SeatBuilds::from_worktree(
                self.cfg.builder.worktree,
            )),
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
}

pub(crate) struct RegistryEntry {
    pub(crate) mutex: Arc<tokio::sync::Mutex<()>>,
    released: watch::Sender<u64>,
}

impl RegistryEntry {
    fn new() -> Self {
        Self {
            mutex: Arc::default(),
            released: watch::channel(0).0,
        }
    }
}

/// Result of attempting to acquire an in-process registry mutex without blocking.
pub(crate) enum RegistryTry {
    Acquired(RegistryGuard),
    Busy(watch::Receiver<u64>),
}

/// Guard holding an in-process registry mutex; notifies seats waiting on this key on drop.
pub struct RegistryGuard {
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    released: watch::Sender<u64>,
    #[cfg(any(test, feature = "test-util"))]
    notify: watch::Sender<u64>,
}

impl Drop for RegistryGuard {
    fn drop(&mut self) {
        self.guard.take();
        self.released.send_modify(|n| *n = n.wrapping_add(1));
        #[cfg(any(test, feature = "test-util"))]
        self.notify.send_modify(|n| *n = n.wrapping_add(1));
    }
}

fn registry_entry_locked(
    reg: &mut std::collections::BTreeMap<String, Arc<RegistryEntry>>,
    key: &str,
) -> Arc<RegistryEntry> {
    reg.retain(|_, e| {
        Arc::strong_count(e) > 1
            || Arc::strong_count(&e.mutex) > 1
            || e.released.receiver_count() > 0
    });
    reg.entry(key.to_string())
        .or_insert_with(|| Arc::new(RegistryEntry::new()))
        .clone()
}

impl<B: BusApi> Bridge<B> {
    /// The registry lock of the tree `key` (hgl-ai#58). Entries no one holds, clones, or waits
    /// for are dropped here.
    fn registry_entry(&self, key: &str) -> Arc<RegistryEntry> {
        let mut reg = lock(&self.registry);
        registry_entry_locked(&mut reg, key)
    }

    fn build_guard(
        &self,
        entry: &RegistryEntry,
        guard: tokio::sync::OwnedMutexGuard<()>,
    ) -> RegistryGuard {
        #[cfg(any(test, feature = "test-util"))]
        self.registry_notify.send_modify(|n| *n = n.wrapping_add(1));
        RegistryGuard {
            guard: Some(guard),
            released: entry.released.clone(),
            #[cfg(any(test, feature = "test-util"))]
            notify: self.registry_notify.clone(),
        }
    }

    pub async fn registry_lock(&self, key: &str) -> RegistryGuard {
        let entry = self.registry_entry(key);
        let guard = entry.mutex.clone().lock_owned().await;
        self.build_guard(&entry, guard)
    }

    pub(crate) fn try_registry_lock_or_watch(&self, key: &str) -> RegistryTry {
        let mut reg = lock(&self.registry);
        let entry = registry_entry_locked(&mut reg, key);
        let rx = entry.released.subscribe();
        match entry.mutex.clone().try_lock_owned() {
            Ok(guard) => {
                drop(rx);
                drop(reg);
                RegistryTry::Acquired(self.build_guard(&entry, guard))
            }
            Err(_) => {
                drop(reg);
                RegistryTry::Busy(rx)
            }
        }
    }

    pub fn try_registry_lock(&self, key: &str) -> Option<RegistryGuard> {
        match self.try_registry_lock_or_watch(key) {
            RegistryTry::Acquired(guard) => Some(guard),
            RegistryTry::Busy(_) => None,
        }
    }

    pub(crate) async fn report(&self, stopped: Option<watch::Receiver<bool>>) {
        self.roles.report(self, stopped).await;
    }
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
    deferred_deregister: &[String],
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
    if !deferred_deregister.is_empty() {
        let _ = write!(
            s,
            "; registry deregistration deferred ({})",
            deferred_deregister.join("; ")
        );
    }
    s.push('.');
    s
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::*;

    #[test]
    fn registry_entry_stays_live_from_lookup_through_lock_or_watch() {
        let mut reg: BTreeMap<String, Arc<RegistryEntry>> = BTreeMap::new();
        let entry = registry_entry_locked(&mut reg, "k1");
        let _ = registry_entry_locked(&mut reg, "k2");
        assert!(Arc::ptr_eq(&entry, &registry_entry_locked(&mut reg, "k1")));
        let _guard = entry.mutex.clone().try_lock_owned().unwrap();
        let again = registry_entry_locked(&mut reg, "k1");
        assert!(again.mutex.clone().try_lock_owned().is_err());
        drop(_guard);
        drop(entry);
        drop(again);
        let _ = registry_entry_locked(&mut reg, "k2");
        assert!(!reg.contains_key("k1"));
    }
}
