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

    fn can_retry(&self) -> bool {
        !self.running
            && self.lane.has_entry()
            && self.lane.held().is_some()
            && self.lane.doubt().is_none()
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
    pending_waits: Vec<(String, Arc<Lane>, oneshot::Receiver<()>)>,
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
        if warn.is_none() {
            lane_warn.reread();
        }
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
            pending_waits: Vec::new(),
        }
    }

    pub(super) fn started(&self) -> bool {
        self.started
    }

    pub(super) fn at_once(&self) -> usize {
        self.at_once
    }

    pub(super) fn is_busy_or_held(&self, key: &str) -> bool {
        self.slots
            .get(key)
            .is_some_and(|s| s.running || s.lane.held().is_some())
    }

    pub(super) fn drain_waits(&mut self, waits: &mut Waits) {
        for (key, lane, rx) in self.pending_waits.drain(..) {
            waits.push(Box::pin(async move {
                tokio::select! {
                    biased;
                    _ = rx => WaitDone { key, result: None },
                    res = lane.wait() => WaitDone { key, result: Some(res) },
                }
            }));
        }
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

    fn sync_hold(&mut self, key: &str, lane: &Lane) {
        let held = lane.held();
        let again = (held.is_some() && lane.has_entry() && lane.doubt().is_none())
            .then(|| self.hub.clock().now() + self.retry);
        if let Some(slot) = self.slots.get_mut(key) {
            slot.again = again;
        }
        self.status.send_modify(|s| match held {
            Some(why) => _ = s.held_lanes.insert(key.to_owned(), why),
            None => _ = s.held_lanes.remove(key),
        });
    }

    fn insert_lane(&mut self, key: &str, lane: Arc<Lane>, sync: bool) {
        self.used = true;
        if let Some(seq) = lane.head_evt_seq() {
            self.last_evt_seq = self.last_evt_seq.max(seq);
        }
        self.slots.insert(
            key.to_owned(),
            Slot {
                lane: lane.clone(),
                running: false,
                dirty: false,
                again: None,
                ticket: None,
                cancel_wait: None,
            },
        );
        self.sync_hold(key, &lane);
        self.assign_ticket(key);
        if sync {
            self.sync_wait(key);
        }
    }

    /// List `doc.<unit>.lane.` once at start, open each lane, send unsent effects and sweep
    /// closed ones.
    pub(super) async fn start(&mut self) -> Result<()> {
        if self.started {
            return Ok(());
        }
        self.started = true;
        for key in journal::lanes(&*self.hub, &self.unit).await? {
            self.open_slot(&key, false).await?;
        }
        self.sweep_closed().await
    }

    async fn open_slot(&mut self, key: &str, keep_empty: bool) -> Result<Option<Arc<Lane>>> {
        if let Some(slot) = self.slots.get(key) {
            return Ok(Some(slot.lane.clone()));
        }
        let lane = Arc::new(Lane::open(self.hub.clone(), &self.unit, key).await?);
        let handed = lane.take_handed_to();
        let ret = if !keep_empty && lane.gone() && !lane.has_entry() {
            None
        } else {
            self.insert_lane(key, lane.clone(), !keep_empty);
            Some(lane)
        };
        self.poke_handed(handed).await?;
        Ok(ret)
    }

    pub(super) async fn take(&mut self, key: &str, msg: &Message) -> Result<()> {
        if msg.place.stream == EVENTS {
            self.last_evt_seq = self.last_evt_seq.max(msg.place.seq);
        }
        let lane = self.open_slot(key, true).await?.expect("kept open");
        lane.take(msg).await?;
        Ok(())
    }

    pub(super) async fn after_ack(&mut self, key: &str) -> Result<()> {
        if let Some(slot) = self.slots.get(key)
            && !slot.running
            && slot.lane.closed()
            && !slot.lane.has_entry()
        {
            slot.lane.clone().sweep().await?;
        }
        self.assign_ticket(key);
        self.sync_wait(key);
        self.schedule_sweep();
        Ok(())
    }

    pub(super) async fn open_for_unskip(&mut self, key: &str) -> Result<Arc<Lane>> {
        Ok(self.open_slot(key, true).await?.expect("kept open"))
    }

    pub(super) async fn after_unskip(&mut self, key: &str) -> Result<()> {
        let Some(lane) = self.slots.get(key).map(|s| s.lane.clone()) else {
            return Ok(());
        };
        self.sync_hold(key, &lane);
        self.settle_lane(key, lane.take_handed_to()).await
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

    /// Earliest wake for a held-lane retry (only when a step can start) or a deferred sweep.
    pub(super) fn next_wake(&self, can_start: bool) -> Option<Time> {
        let retry = can_start.then(|| {
            self.slots
                .values()
                .filter(|s| s.can_retry())
                .filter_map(|s| s.again)
                .min()
        });
        retry.flatten().into_iter().chain(self.next_sweep).min()
    }

    pub(super) fn sweep_due(&self, now: Time) -> bool {
        self.next_sweep.is_some_and(|at| now >= at)
    }

    pub(super) async fn finish_step(&mut self, done: StepDone) -> Result<()> {
        let Some(slot) = self.slots.get_mut(&done.key) else {
            return done.result;
        };
        slot.running = false;
        let (dirty, lane) = (std::mem::take(&mut slot.dirty), slot.lane.clone());
        done.result?;
        if dirty {
            lane.refresh().await?;
        }
        self.sync_hold(&done.key, &lane);
        self.settle_lane(&done.key, lane.take_handed_to()).await
    }

    async fn settle_lane(&mut self, key: &str, handed: Vec<String>) -> Result<()> {
        self.assign_ticket(key);
        self.sync_wait(key);
        self.poke_handed(handed).await?;
        self.sweep_closed().await
    }

    pub(super) async fn finish_wait(&mut self, done: WaitDone) -> Result<()> {
        let Some(res) = done.result else {
            return Ok(());
        };
        if let Some(slot) = self.slots.get_mut(&done.key) {
            slot.cancel_wait = None;
        }
        res?;
        self.assign_ticket(&done.key);
        self.sync_wait(&done.key);
        Ok(())
    }

    fn sync_wait(&mut self, key: &str) {
        let Some(slot) = self.slots.get_mut(key) else {
            return;
        };
        if !slot.running && slot.lane.gone() && !slot.lane.has_entry() {
            self.slots.remove(key);
            return;
        }
        if slot.again.is_none() && slot.can_retry() {
            slot.again = Some(self.hub.clock().now() + self.retry);
        }
        if slot.lane.has_waits() && !slot.lane.closed() {
            if slot.cancel_wait.is_none() {
                let (tx, rx) = oneshot::channel();
                slot.cancel_wait = Some(tx);
                self.pending_waits
                    .push((key.to_owned(), slot.lane.clone(), rx));
            }
        } else {
            slot.cancel_wait = None;
        }
    }

    async fn poke_handed(&mut self, targets: Vec<String>) -> Result<()> {
        let mut queue: VecDeque<String> = targets.into();
        while let Some(target) = queue.pop_front() {
            if let Some(slot) = self.slots.get_mut(&target) {
                if slot.running {
                    slot.dirty = true;
                } else {
                    slot.lane.clone().refresh().await?;
                    self.assign_ticket(&target);
                    self.sync_wait(&target);
                }
            } else {
                let lane = Arc::new(Lane::open(self.hub.clone(), &self.unit, &target).await?);
                queue.extend(lane.take_handed_to());
                if !lane.gone() || lane.has_entry() {
                    self.insert_lane(&target, lane, true);
                }
            }
        }
        Ok(())
    }
}
