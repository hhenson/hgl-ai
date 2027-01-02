//! Per-key lanes of a unit's work (hgl-ai#8853): messages appended and acknowledged, steps
//! run in EVT order up to `[kit] lanes_at_once`, held lanes passed by, waits and hands
//! followed, and closed lanes swept.

use std::collections::{BTreeMap, VecDeque};
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use tokio::sync::{oneshot, watch};

use super::Status;
use crate::clock::Time;
use crate::hub::{EVENTS, Hub, Message, Result};
use crate::journal::{self, Lane};
use crate::settings::Count;

mod step;
#[cfg(test)]
mod tests;

pub(super) use step::SkipTarget;

const AT_ONCE: RangeInclusive<u64> = 1..=64;
const DEFAULT_WARN: u64 = 100;
const WARN: RangeInclusive<u64> = 1..=100_000;

pub(super) type Steps<'a> = FuturesUnordered<BoxFuture<'a, StepDone>>;
pub(super) type Waits = FuturesUnordered<BoxFuture<'static, WaitDone>>;

pub(super) struct StepDone {
    pub key: String,
    pub result: Result<()>,
}

pub(super) struct WaitDone {
    pub key: String,
    /// `None` where cancelled because the lane closed or no longer waits.
    pub result: Option<Result<()>>,
}

struct Slot {
    lane: Arc<Lane>,
    running: bool,
    dirty: bool,
    again: Option<Time>,
    ticket: Option<(u64, u64)>,
    cancel_wait: Option<oneshot::Sender<()>>,
}

impl Slot {
    fn unswept(&self) -> bool {
        !self.running && self.lane.closed() && !self.lane.gone() && !self.lane.has_entry()
    }

    fn order(&self) -> (bool, (u64, u64)) {
        let pos = match self.lane.head_evt_seq() {
            Some(seq) => (seq, 0),
            None => self.ticket.unwrap_or((0, 0)),
        };
        (self.lane.held().is_some(), pos)
    }
}

pub(super) struct Lanes {
    hub: Arc<dyn Hub>,
    unit: String,
    retry: chrono::Duration,
    history: usize,
    status: watch::Sender<Status>,
    at_once: usize,
    warn: Count,
    warn_override: Option<usize>,
    started: bool,
    used: bool,
    last_evt_seq: u64,
    next_ticket: u64,
    next_sweep: Option<Time>,
    slots: BTreeMap<String, Slot>,
}

impl Lanes {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        hub: Arc<dyn Hub>,
        unit: String,
        file: Option<PathBuf>,
        retry: chrono::Duration,
        history: usize,
        status: watch::Sender<Status>,
        at_once: Option<usize>,
        warn: Option<usize>,
    ) -> Self {
        let mut count = Count::new(file.clone(), "lanes_at_once", 1, AT_ONCE);
        if at_once.is_none()
            && let Some(why) = count.reread()
        {
            tracing::warn!(%why, "starting");
        }
        let mut lane_warn = Count::new(file, "lane_warn", DEFAULT_WARN, WARN);
        lane_warn.reread();
        Self {
            hub,
            unit,
            retry,
            history,
            status,
            at_once: at_once.unwrap_or(count.n as usize).max(1),
            warn: lane_warn,
            warn_override: warn,
            started: false,
            used: false,
            last_evt_seq: 0,
            next_ticket: 0,
            next_sweep: None,
            slots: BTreeMap::new(),
        }
    }

    pub(super) fn started(&self) -> bool {
        self.started
    }

    pub(super) fn at_once(&self) -> usize {
        self.at_once
    }

    pub(super) fn is_running(&self, key: &str) -> bool {
        self.slots.get(key).is_some_and(|s| s.running)
    }

    fn assign_ticket(&mut self, key: &str) {
        let needs = self.slots.get(key).is_some_and(|s| {
            s.lane.has_entry() && s.lane.head_evt_seq().is_none() && s.ticket.is_none()
        });
        if needs {
            self.next_ticket += 1;
            let ticket = (self.last_evt_seq, self.next_ticket);
            if let Some(slot) = self.slots.get_mut(key) {
                slot.ticket = Some(ticket);
            }
        }
    }

    fn insert_lane(&mut self, key: &str, lane: Arc<Lane>, sync: bool, waits: &mut Waits) {
        self.used = true;
        if let Some(seq) = lane.head_evt_seq() {
            self.last_evt_seq = self.last_evt_seq.max(seq);
        }
        let held = lane.held();
        let again =
            (held.is_some() && lane.doubt().is_none()).then(|| self.hub.clock().now() + self.retry);
        if let Some(why) = held {
            self.status
                .send_modify(|s| _ = s.held_lanes.insert(key.to_owned(), why));
        }
        self.slots.insert(
            key.to_owned(),
            Slot {
                lane,
                running: false,
                dirty: false,
                again,
                ticket: None,
                cancel_wait: None,
            },
        );
        self.assign_ticket(key);
        if sync {
            self.sync_wait(key, waits);
        }
    }

    /// List `doc.<unit>.lane.` once at start, open each lane, send unsent effects and sweep
    /// closed ones.
    pub(super) async fn start(&mut self, waits: &mut Waits) -> Result<()> {
        if self.started {
            return Ok(());
        }
        self.started = true;
        for key in journal::lanes(&*self.hub, &self.unit).await? {
            self.open_slot(&key, false, waits).await?;
        }
        self.sweep_closed(waits).await
    }

    async fn open_slot(
        &mut self,
        key: &str,
        keep_empty: bool,
        waits: &mut Waits,
    ) -> Result<Option<Arc<Lane>>> {
        if let Some(slot) = self.slots.get(key) {
            return Ok(Some(slot.lane.clone()));
        }
        let lane = Arc::new(Lane::open(self.hub.clone(), &self.unit, key).await?);
        let handed = lane.take_handed_to();
        let ret = if !keep_empty && lane.gone() && !lane.has_entry() {
            None
        } else {
            self.insert_lane(key, lane.clone(), !keep_empty, waits);
            Some(lane)
        };
        self.poke_handed(handed, waits).await?;
        Ok(ret)
    }

    pub(super) async fn take(&mut self, key: &str, msg: &Message, waits: &mut Waits) -> Result<()> {
        if msg.place.stream == EVENTS {
            self.last_evt_seq = self.last_evt_seq.max(msg.place.seq);
        }
        let lane = self.open_slot(key, true, waits).await?.expect("kept open");
        lane.take(msg).await?;
        Ok(())
    }

    pub(super) async fn after_ack(&mut self, key: &str, waits: &mut Waits) -> Result<()> {
        if let Some(slot) = self.slots.get(key)
            && !slot.running
            && slot.lane.closed()
            && !slot.lane.has_entry()
        {
            slot.lane.clone().sweep().await?;
        }
        self.assign_ticket(key);
        self.sync_wait(key, waits);
        self.schedule_sweep();
        Ok(())
    }

    pub(super) async fn open_for_unskip(
        &mut self,
        key: &str,
        waits: &mut Waits,
    ) -> Result<Arc<Lane>> {
        Ok(self.open_slot(key, true, waits).await?.expect("kept open"))
    }

    pub(super) async fn after_unskip(&mut self, key: &str, waits: &mut Waits) -> Result<()> {
        let Some(lane) = self.slots.get(key).map(|s| s.lane.clone()) else {
            return Ok(());
        };
        self.settle_lane(key, lane.take_handed_to(), waits).await
    }

    /// Next lane eligible to start a step: unheld before held retries, in EVT order.
    pub(super) fn next_ready(&self, now: Time, max_evt_seq: Option<u64>) -> Option<String> {
        self.slots
            .iter()
            .filter(|(_, s)| !s.running && s.lane.has_entry() && s.lane.doubt().is_none())
            .filter(|(_, s)| {
                let held = s.lane.held().is_some();
                !(max_evt_seq.is_some() && held) && (!held || s.again.is_some_and(|t| t <= now))
            })
            .filter(|(_, s)| {
                max_evt_seq.is_none_or(|limit| match s.lane.head_evt_seq() {
                    Some(seq) => seq < limit,
                    None => s.ticket.is_some_and(|(seq, _)| seq < limit),
                })
            })
            .min_by(|(ka, a), (kb, b)| a.order().cmp(&b.order()).then_with(|| ka.cmp(kb)))
            .map(|(k, _)| k.clone())
    }

    pub(super) fn next_retry(&self) -> Option<Time> {
        self.slots
            .values()
            .filter(|s| !s.running && s.lane.held().is_some() && s.lane.doubt().is_none())
            .filter_map(|s| s.again)
            .chain(self.next_sweep)
            .min()
    }

    pub(super) async fn finish_step(&mut self, done: StepDone, waits: &mut Waits) -> Result<()> {
        let Some(slot) = self.slots.get_mut(&done.key) else {
            return done.result;
        };
        slot.running = false;
        let (dirty, lane) = (std::mem::take(&mut slot.dirty), slot.lane.clone());
        done.result?;
        if dirty {
            lane.refresh().await?;
        }
        let held = lane.held();
        let again =
            (held.is_some() && lane.doubt().is_none()).then(|| self.hub.clock().now() + self.retry);
        if let Some(slot) = self.slots.get_mut(&done.key) {
            slot.again = again;
        }
        self.status.send_modify(|s| match held {
            Some(why) => _ = s.held_lanes.insert(done.key.clone(), why),
            None => _ = s.held_lanes.remove(&done.key),
        });
        self.settle_lane(&done.key, lane.take_handed_to(), waits)
            .await
    }

    async fn settle_lane(
        &mut self,
        key: &str,
        handed: Vec<String>,
        waits: &mut Waits,
    ) -> Result<()> {
        self.assign_ticket(key);
        self.sync_wait(key, waits);
        self.poke_handed(handed, waits).await?;
        self.sweep_closed(waits).await
    }

    pub(super) async fn finish_wait(&mut self, done: WaitDone, waits: &mut Waits) -> Result<()> {
        let Some(res) = done.result else {
            return Ok(());
        };
        if let Some(slot) = self.slots.get_mut(&done.key) {
            slot.cancel_wait = None;
        }
        res?;
        self.assign_ticket(&done.key);
        self.sync_wait(&done.key, waits);
        Ok(())
    }

    fn sync_wait(&mut self, key: &str, waits: &mut Waits) {
        let Some(slot) = self.slots.get_mut(key) else {
            return;
        };
        if !slot.running && slot.lane.gone() && !slot.lane.has_entry() {
            self.slots.remove(key);
            return;
        }
        if slot.lane.has_waits() && !slot.lane.closed() {
            if slot.cancel_wait.is_none() {
                let (tx, rx) = oneshot::channel();
                slot.cancel_wait = Some(tx);
                let (lane, key) = (slot.lane.clone(), key.to_owned());
                waits.push(Box::pin(async move {
                    tokio::select! {
                        biased;
                        _ = rx => WaitDone { key, result: None },
                        res = lane.wait() => WaitDone { key, result: Some(res) },
                    }
                }));
            }
        } else {
            slot.cancel_wait = None;
        }
    }

    async fn poke_handed(&mut self, targets: Vec<String>, waits: &mut Waits) -> Result<()> {
        let mut queue: VecDeque<String> = targets.into();
        while let Some(target) = queue.pop_front() {
            if let Some(slot) = self.slots.get_mut(&target) {
                if slot.running {
                    slot.dirty = true;
                } else {
                    slot.lane.clone().refresh().await?;
                    self.assign_ticket(&target);
                    self.sync_wait(&target, waits);
                }
            } else {
                let lane = Arc::new(Lane::open(self.hub.clone(), &self.unit, &target).await?);
                queue.extend(lane.take_handed_to());
                if !lane.gone() || lane.has_entry() {
                    self.insert_lane(&target, lane, true, waits);
                }
            }
        }
        Ok(())
    }

    pub(super) async fn sweep_closed(&mut self, waits: &mut Waits) -> Result<()> {
        let closed: Vec<_> = self
            .slots
            .iter()
            .filter(|(_, s)| s.unswept())
            .map(|(k, s)| (k.clone(), s.lane.clone()))
            .collect();
        for (key, lane) in closed {
            lane.sweep().await?;
            self.sync_wait(&key, waits);
        }
        self.schedule_sweep();
        Ok(())
    }

    fn schedule_sweep(&mut self) {
        let any = self.slots.values().any(Slot::unswept);
        self.next_sweep = any.then(|| self.hub.clock().now() + self.retry);
    }
}
