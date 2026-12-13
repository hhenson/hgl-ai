//! Access to the real delivery loop for the bridge and roles integration harness.

use std::sync::Arc;
use std::time::Duration;

use hgl_ai_config::SeatConfig;
use hgl_ai_proto::Seat;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::{Bridge, BusApi, InboxApi, RunState, SeatRt, lock};

pub const DELIVERY_BATCH: usize = crate::DELIVERY_BATCH;
pub const SETTLE_TRIES: usize = crate::inbox_record::SETTLE_TRIES;

pub fn new_seat(cfg: SeatConfig) -> Arc<SeatRt> {
    Arc::new(SeatRt::new(cfg, Arc::default()))
}

pub fn set_served<B: BusApi>(bridge: &Bridge<B>, cfg: SeatConfig) {
    lock(&bridge.served).insert(cfg.name.clone(), new_seat(cfg));
}

pub fn lose_seat(seat: &SeatRt) {
    seat.lost.send_replace(true);
}

pub fn holds_registry_lock<B: BusApi>(bridge: &Bridge<B>, key: &str) -> bool {
    lock(&bridge.registry)
        .get(key)
        .is_some_and(|e| e.mutex.try_lock().is_err())
}

pub async fn wait_registry_lock<B: BusApi>(bridge: &Bridge<B>, key: &str) {
    let mut rx = bridge.registry_notify.subscribe();
    loop {
        rx.borrow_and_update();
        if holds_registry_lock(bridge, key) {
            return;
        }
        rx.changed().await.expect("registry notify");
    }
}

pub fn cleanup_retries<B: BusApi>(bridge: &Bridge<B>) -> u64 {
    *bridge.cleanup_retried.borrow()
}

pub async fn wait_cleanup_retries<B: BusApi>(bridge: &Bridge<B>, min: u64) {
    let mut rx = bridge.cleanup_retried.subscribe();
    loop {
        if *rx.borrow_and_update() >= min {
            return;
        }
        rx.changed().await.expect("cleanup retried");
    }
}

pub fn cleanup_due_delay<B: BusApi>(bridge: &Bridge<B>) -> Option<Duration> {
    *bridge.cleanup_due_delay.borrow()
}

pub fn deferred_retries<B: BusApi>(bridge: &Bridge<B>) -> u64 {
    *bridge.deferred_retried.borrow()
}

pub async fn wait_deferred_retries<B: BusApi>(bridge: &Bridge<B>, min: u64) {
    let mut rx = bridge.deferred_retried.subscribe();
    loop {
        if *rx.borrow_and_update() >= min {
            return;
        }
        rx.changed().await.expect("deferred retried");
    }
}

pub fn host_id<B: BusApi>(bridge: &Bridge<B>) -> &str {
    &bridge.host_id
}

pub fn disk_watch<B: BusApi>(bridge: &Arc<Bridge<B>>) -> Option<JoinHandle<()>> {
    bridge.disk_watch()
}

pub async fn report<B: BusApi>(bridge: &Bridge<B>) {
    bridge.report(None).await;
}

pub struct LoopResult {
    pub lost: Option<bool>,
}

pub async fn serve_inbox<B: BusApi>(
    bridge: Arc<Bridge<B>>,
    seat: &Arc<SeatRt>,
    state: watch::Receiver<RunState>,
    rx: mpsc::Receiver<Option<B::Delivery>>,
    sync: mpsc::UnboundedSender<()>,
    stop: watch::Sender<bool>,
    fetcher: JoinHandle<()>,
) -> LoopResult {
    let end = bridge
        .serve_inbox(seat, state.into(), rx, sync, stop, fetcher)
        .await;
    LoopResult { lost: end.lost }
}

pub async fn fetch_inbox<I: InboxApi>(
    seat: Seat,
    tx: mpsc::Sender<Option<I::Delivery>>,
    sync: mpsc::UnboundedReceiver<()>,
    stopped: watch::Receiver<bool>,
    inbox: I,
    limits: (usize, Duration),
    awake: watch::Receiver<bool>,
) {
    crate::fetch_inbox(seat, tx, sync, stopped, inbox, limits, awake).await;
}
