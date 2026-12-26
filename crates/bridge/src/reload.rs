//! Reconcile seat workers without disturbing other seats or the host lifecycle.

use std::collections::BTreeMap;
use std::future::pending;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hgl_ai_bus::upgrade::{BinaryId, replaced};
use tokio::sync::watch;
use tokio::task::{Id, JoinSet};

use super::{Bridge, BusApi, Config, RunState, Seat, SeatConfig, SeatRt, down};
use crate::usage::UsageWorkers;

struct Worker {
    id: Id,
    cfg: SeatConfig,
    retire: watch::Sender<bool>,
}

#[derive(Clone)]
pub(crate) struct SeatControl {
    pub(crate) bridge: watch::Receiver<RunState>,
    retire: Option<watch::Receiver<bool>>,
}

pub(crate) struct SeatRunGuard<'a> {
    _bridge: watch::Ref<'a, RunState>,
    _retire: Option<watch::Ref<'a, bool>>,
    state: RunState,
}

impl Deref for SeatRunGuard<'_> {
    type Target = RunState;

    fn deref(&self) -> &RunState {
        &self.state
    }
}

impl SeatControl {
    /// Hold both signal locks through dispatch commit. Either a bridge handover
    /// or a seat removal can fence a turn that has not yet started.
    pub(crate) fn borrow(&self) -> SeatRunGuard<'_> {
        let bridge = self.bridge.borrow();
        let retire = self.retire.as_ref().map(watch::Receiver::borrow);
        let state = match *bridge {
            RunState::Serving if !self.is_open() => RunState::Shutdown,
            RunState::Serving if retire.as_deref() == Some(&true) => RunState::RetireSeat,
            state => state,
        };
        SeatRunGuard {
            _bridge: bridge,
            _retire: retire,
            state,
        }
    }

    pub(crate) fn state_and_update(&mut self) -> RunState {
        drop(self.bridge.borrow_and_update());
        if let Some(retire) = &mut self.retire {
            drop(retire.borrow_and_update());
        }
        *self.borrow()
    }

    pub(crate) fn is_open(&self) -> bool {
        self.bridge.has_changed().is_ok()
    }

    pub(crate) async fn changed(&mut self) {
        match &mut self.retire {
            Some(retire) => tokio::select! {
                _ = self.bridge.changed() => {},
                _ = retire.changed() => {},
            },
            None => {
                let _ = self.bridge.changed().await;
            }
        }
    }
}

#[cfg(feature = "test-util")]
impl From<watch::Receiver<RunState>> for SeatControl {
    fn from(bridge: watch::Receiver<RunState>) -> Self {
        Self {
            bridge,
            retire: None,
        }
    }
}

pub(super) struct SeatWorkers<'a, B: BusApi> {
    bridge: &'a Arc<Bridge<B>>,
    data: PathBuf,
    control: watch::Receiver<RunState>,
    can_serve_headless: bool,
    desired: BTreeMap<Seat, SeatConfig>,
    workers: BTreeMap<Seat, Worker>,
    tasks: JoinSet<()>,
    usage: UsageWorkers,
}

impl<'a, B: BusApi> SeatWorkers<'a, B> {
    pub(super) fn new(
        bridge: &'a Arc<Bridge<B>>,
        data: PathBuf,
        control: watch::Receiver<RunState>,
        seats: Vec<SeatConfig>,
    ) -> Self {
        Self {
            bridge,
            data,
            control,
            can_serve_headless: seats.iter().any(|s| s.headless),
            desired: by_name(seats),
            workers: BTreeMap::new(),
            tasks: JoinSet::new(),
            usage: UsageWorkers::default(),
        }
    }

    pub(super) async fn run(
        &mut self,
        only: &[Seat],
        mut reload: Option<(PathBuf, BinaryId)>,
        services: &mut JoinSet<()>,
        probes_stopped: watch::Receiver<bool>,
        seat_updates: Option<watch::Sender<Vec<SeatConfig>>>,
    ) {
        let mut lost = self.bridge.power_lost.subscribe();
        let mut control_open = true;
        self.reconcile(services, &probes_stopped, false);
        loop {
            let mut state = *self.control.borrow_and_update();
            let power_lost = *lost.borrow();
            if power_lost || (!control_open && state == RunState::Serving) {
                state = RunState::Shutdown;
            }
            if state != RunState::Serving && self.tasks.is_empty() {
                break;
            }
            tokio::select! {
                biased;
                result = self.control.changed(), if control_open => control_open = result.is_ok(),
                _ = down(&mut lost), if !power_lost => {},
                Some(result) = self.tasks.join_next_with_id() => {
                    let id = match result {
                        Ok((id, ())) => id,
                        Err(e) => {
                            tracing::error!("bridge seat task failed: {e}");
                            e.id()
                        }
                    };
                    let name = self.workers.iter()
                        .find_map(|(name, worker)| (worker.id == id).then(|| name.clone()));
                    let retired = name.and_then(|name| self.workers.remove(&name))
                        .is_some_and(|worker| *worker.retire.borrow());
                    if retired && state == RunState::Serving {
                        self.reconcile(services, &probes_stopped, true);
                    }
                }
                id = changed_config(reload.as_ref()), if state == RunState::Serving => {
                    let (path, previous) = reload.as_mut().expect("watching config");
                    *previous = id;
                    if let Some(seats) = self.load(path, only) {
                        if let Some(updates) = &seat_updates {
                            updates.send_replace(seats.clone());
                        }
                        self.desired = by_name(seats);
                        self.reconcile(services, &probes_stopped, true);
                    }
                }
            }
        }
    }

    fn reconcile(
        &mut self,
        services: &mut JoinSet<()>,
        shutdown: &watch::Receiver<bool>,
        check_runtime: bool,
    ) {
        if *self.control.borrow() != RunState::Serving || *self.bridge.power_lost.borrow() {
            return;
        }
        for (name, worker) in &self.workers {
            if self.desired.get(name) != Some(&worker.cfg) {
                worker.retire.send_replace(true);
            }
        }
        self.bridge.ensure_seat_usage(
            &mut self.usage,
            self.desired.values(),
            services,
            shutdown.clone(),
        );
        let usage = self.usage.queues();
        for (name, cfg) in &self.desired {
            self.workers.entry(name.clone()).or_insert_with(|| {
                let (retire, retiring) = watch::channel(false);
                let control = SeatControl {
                    bridge: self.control.clone(),
                    retire: Some(retiring),
                };
                let bridge = self.bridge.clone();
                let seat = Arc::new(SeatRt::new(cfg.clone(), usage.clone()));
                let data = self.data.clone();
                let task = self.tasks.spawn(async move {
                    if check_runtime {
                        bridge.check_runtimes(std::slice::from_ref(&seat.cfg)).await;
                    }
                    bridge.seat_main(seat, data, control).await;
                });
                Worker {
                    id: task.id(),
                    cfg: cfg.clone(),
                    retire,
                }
            });
        }
    }

    fn load(&self, path: &Path, only: &[Seat]) -> Option<Vec<SeatConfig>> {
        let Ok(mut cfg) = Config::load(path) else {
            tracing::warn!("invalid configuration; keeping the current seats");
            return None;
        };
        if let Err(error) = hgl_ai_bus::privilege::check_bridge(&cfg) {
            tracing::warn!(%error, "keeping the current seats");
            return None;
        }
        let seats: Vec<_> = if only.is_empty() {
            cfg.default_bridge_seats().cloned().collect()
        } else {
            only.iter()
                .filter_map(|name| cfg.seat(name.as_str()).cloned())
                .collect()
        };
        let same_policy = cfg.node_policy() == self.bridge.cfg.node_policy();
        cfg.seats.clone_from(&self.bridge.cfg.seats);
        // Read by each `hgl-ai cap`, not by the bridge.
        cfg.cap.clone_from(&self.bridge.cfg.cap);
        let minutes = cfg.limits.silent_turn_minutes;
        cfg.limits.silent_turn_minutes = self.bridge.cfg.limits.silent_turn_minutes;
        if cfg != self.bridge.cfg
            || !same_policy
            || (!self.can_serve_headless && seats.iter().any(|s| s.headless))
        {
            tracing::warn!(
                "configuration changes require a bridge handover; keeping the current seats"
            );
            return None;
        }
        if let Err(error) = self.bridge.check_seat_usage(&seats) {
            tracing::warn!(%error, "keeping the current seats");
            return None;
        }
        self.bridge
            .opts
            .silent_turn_minutes
            .send_if_modified(|current| std::mem::replace(current, minutes) != minutes);
        Some(seats)
    }

    pub(super) async fn drain_usage(self) {
        self.usage.drain().await;
    }
}

fn by_name(seats: Vec<SeatConfig>) -> BTreeMap<Seat, SeatConfig> {
    seats
        .into_iter()
        .map(|cfg| (cfg.name.clone(), cfg))
        .collect()
}

async fn changed_config(watch: Option<&(PathBuf, BinaryId)>) -> BinaryId {
    let Some((path, previous)) = watch else {
        return pending().await;
    };
    let mut latest = *previous;
    replaced(path, *previous, Duration::from_millis(500), |path| {
        BinaryId::of(path).inspect(|id| latest = *id)
    })
    .await;
    latest
}
