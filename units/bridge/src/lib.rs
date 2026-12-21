//! A bridge serves the control seats assigned to one host. The host loop owns
//! admission and drain decisions. Only roles commands run concurrently.
mod activity;
mod completion;
mod dispatch;
mod dispatch_hold;
mod events;
mod lock;
mod note_send;
mod recovery;
mod requests;
mod role_service;
mod routing;
mod service;

use activity::Activity;
use anyhow::{Context, Result, ensure};
use dispatch_hold::{Hold, SeatConfig};
use futures::{StreamExt, stream::FuturesUnordered};
use hgl_ai_kit::{
    self as kit, Delivery, Doc, Draft, Hub, Message, Reply, Revision, Time, clock::utc_stamp,
    hub::new_id, testing::player::Contracts,
};
use lock::FileLock;
use role_service::{Job, TurnOut};
use serde::Deserialize;
use serde_json::{Value, json};
use service::RunRequest;
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};

const RULES: &str = "doc.rules.rules";

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    pub host: String,
    pub roles: PathBuf,
    pub data_dir: PathBuf,
    pub contracts: PathBuf,
    /// Legacy family/tier pins, for a fleet row without a pinned model.
    #[serde(default)]
    pub models: BTreeMap<String, BTreeMap<String, String>>,
}

impl Options {
    pub fn load() -> kit::settings::Result<Self> {
        kit::settings::load("bridge")
    }
}

#[derive(Clone)]
struct Bus {
    hub: Arc<dyn Hub>,
    contracts: Arc<Mutex<Contracts>>,
    publications: Arc<events::Publications>,
}

impl Bus {
    async fn record<'a>(&self, doc: &'a Document) -> Result<tokio::sync::MutexGuard<'a, Record>> {
        let mut record = doc.lock().await;
        record.reconcile(self).await?;
        Ok(record)
    }

    // On a restart the acknowledgement can be missing well past the
    // deduplication window. Check the retained event before replaying.
    async fn publish_once(&self, kind: &str, v: u32, id: &str, body: &Value) -> Result<()> {
        self.check(&format!("{kind}.v{v}"), body)?;
        if let Some(stored) = self.hub.fetch(id).await? {
            ensure!(
                stored.env.kind == kind && stored.env.v == v && stored.body == *body,
                "event id already used"
            );
        } else {
            self.hub
                .publish(Draft::new(kind, body.clone()).v(v).id(id))
                .await?;
        }
        Ok(())
    }
    // The kit's schema reader also checks referenced parts. Keep errors
    // independent of the contents of a role's message or a rules document.
    fn check(&self, id: &str, value: &Value) -> Result<()> {
        ensure!(
            self.contracts
                .lock()
                .unwrap()
                .check_value(id, value)
                .is_empty(),
            "invalid {id}"
        );
        Ok(())
    }

    async fn put(
        &self,
        name: &str,
        value: Value,
        at: Option<Revision>,
    ) -> kit::hub::Result<Revision> {
        match at {
            None => self.hub.doc_create(name, value).await,
            Some(r) => self.hub.doc_update(name, value, r).await,
        }
    }
}

// Each mutation keeps the revision that authorized it. A lost comparison
// fences this writer, including a relay with an outstanding request.
struct Record {
    name: String,
    revision: Option<Revision>,
    value: Value,
    writing: Option<PendingWrite>,
}

struct PendingWrite {
    value: Value,
    fence_pending: bool,
}

impl Record {
    // A cancelled save may still commit after the read. Fence its expected
    // revision before discarding the attempt, even for a read-only caller.
    async fn reconcile(&mut self, bus: &Bus) -> Result<()> {
        let Some(writing) = &mut self.writing else {
            return Ok(());
        };
        let host = bus
            .hub
            .identity()
            .strip_prefix("bridge.")
            .context("wrong bridge")?;
        ensure!(
            recovery::owner(bus, &self.name, &self.value, self.revision)
                .await?
                .as_deref()
                == Some(host),
            "seat not held"
        );
        let mut live = bus.hub.doc_get(&self.name).await?;
        if live.as_ref().map(|d| d.revision) == self.revision {
            // The fence can itself lose a reply. Remember both possible
            // commits across cancellation, without replacing the draft.
            let prior = writing.fence_pending;
            writing.fence_pending = true;
            match bus.put(&self.name, self.value.clone(), self.revision).await {
                Ok(revision) => {
                    self.revision = Some(revision);
                    self.writing = None;
                    return Ok(());
                }
                Err(e @ (kit::HubError::Unreachable { .. } | kit::HubError::Invalid(_))) => {
                    return Err(e.into());
                }
                Err(e) => {
                    writing.fence_pending = prior;
                    if !matches!(e, kit::HubError::Conflict { .. }) {
                        return Err(e.into());
                    }
                    live = bus.hub.doc_get(&self.name).await?;
                }
            }
        }
        // Only our exact write or an earlier unconfirmed fence may win.
        let live = live.context("seat disappeared")?;
        ensure!(
            Some(live.revision) > self.revision
                && recovery::owner(bus, &self.name, &live.value, Some(live.revision))
                    .await?
                    .as_deref()
                    == Some(host)
                && (live.value == writing.value
                    || (writing.fence_pending && live.value == self.value)),
            "seat changed during save"
        );
        self.revision = Some(live.revision);
        self.value = live.value;
        self.writing = None;
        Ok(())
    }

    async fn save(&mut self, bus: &Bus, next: Value) -> Result<()> {
        bus.check("doc.bridge.seat.v2", &next)?;
        ensure!(self.writing.is_none(), "unresolved seat write");
        // Set this before yielding. Both a transport error and a dropped
        // future can lose the reply after a successful compare-and-set.
        self.writing = Some(PendingWrite {
            value: next.clone(),
            fence_pending: false,
        });
        match bus.put(&self.name, next, self.revision).await {
            Ok(revision) => {
                self.revision = Some(revision);
                self.value = self.writing.take().unwrap().value;
            }
            Err(e @ (kit::HubError::Unreachable { .. } | kit::HubError::Invalid(_))) => {
                return Err(e.into());
            }
            Err(e) => {
                self.writing = None;
                return Err(e.into());
            }
        }
        Ok(())
    }
}

type Document = Arc<tokio::sync::Mutex<Record>>;
struct RunningTurn {
    id: String,
    delivery: Delivery,
    decision: mpsc::Sender<Value>,
    warning: Arc<Mutex<Option<String>>>,
    ending: bool,
}

struct SeatRt {
    cfg: SeatConfig,
    _lock: FileLock,
    activity: Activity,
    doc: Document,
    inbox: kit::Deliveries,
    replays: requests::Replays,
    pending: VecDeque<Delivery>,
    running: Option<RunningTurn>,
    retiring: bool,
}

#[derive(Default)]
struct RunState {
    revision: u64,
    invalid: bool,
    holds: Vec<Hold>,
    stopped: bool,
    unavailable: Vec<SeatConfig>,
    retiring_docs: Vec<String>,
    retirements: tokio::task::JoinSet<(String, Result<()>)>,
}

type Turns = tokio::task::JoinSet<(String, Result<TurnOut>)>;

pub struct Bridge {
    opts: Options,
    bus: Bus,
    boot: String,
    seats: BTreeMap<String, SeatRt>,
    state: RunState,
    turns: Turns,
    drain: service::Drain,
}

impl Bridge {
    /// The caller supplies the boot as for kit Service::boot. A restart of
    /// this process is not a new boot.
    pub async fn start(
        hub: Arc<dyn Hub>,
        opts: Options,
        boot: Time,
    ) -> kit::hub::Result<kit::Running> {
        service::start(hub, opts, boot).await
    }

    async fn serve_inbox(
        mut self,
        mut rules: kit::Revisions,
        mut requests: mpsc::Receiver<RunRequest>,
    ) -> Result<()> {
        let clock = self.bus.hub.clock();
        let mut forwarded = self
            .bus
            .hub
            .doc_watch(&routing::mailbox(&self.opts.host))
            .await?;
        // A host can restart before the rules document exists. Recover
        // saved decisions without inferring that a pending hold was cleared.
        if self.bus.hub.doc_get(RULES).await?.is_none() {
            self.state.invalid = true;
            self.recover_retired().await?;
            self.reconcile().await?;
        }
        let mut beat = clock.now() + chrono::Duration::seconds(30);
        loop {
            // A hanging refresh must release the seat before another host
            // may acquire it. The hub revision still fences a late write.
            let expiry = beat + chrono::Duration::seconds(60);
            let step = async {
                tokio::select! {
                    biased;
                    () = clock.until(beat) => {
                        beat = clock.now() + chrono::Duration::seconds(30);
                        for seat in self.seats.values_mut() {
                            seat.activity.serving(clock.now());
                            seat.refresh(&self.bus).await?;
                            seat.resume_sends(&self.bus).await?;
                        }
                        if !self.state.invalid {
                            let waiting = std::mem::take(&mut self.state.unavailable);
                            self.take_seats(waiting).await?;
                        }
                        self.recover_retired().await?;
                    }
                    next = rules.next() => {
                        self.reload(next.context("rules watch ended")??).await?;
                        self.recover_retired().await?;
                    }
                    Some(completed) = self.turns.join_next(), if !self.turns.is_empty() => {
                        let (name, out) = completed?;
                        self.seats.get_mut(&name).unwrap().finish(&self.bus, out).await?;
                    }
                    Some(retired) = self.state.retirements.join_next() => {
                        let (key, result) = retired?;
                        if let Err(error) = result {
                            tracing::warn!("retirement of {key} still pending: {error}");
                            self.state.retiring_docs.push(key);
                        }
                    }
                    next = forwarded.next() => self.forwarded(next.context("mailbox closed")??).await?,
                    r = requests.recv() => {
                        let Some(r) = r else {return Ok(false)};
                        let reply = self.answer_soft_limit(&r.msg).await?;
                        let _ = r.reply.send(reply);
                    }
                    (seat, d) = next_delivery(&mut self.seats) => {
                        if let Some(d) = d? {
                            self.seats.get_mut(&seat).unwrap().on_delivery(&self.bus,d).await?;
                        }
                    }
                }
                self.reconcile().await?;
                Ok::<_, anyhow::Error>(true)
            };
            tokio::select! {
                biased;
                () = clock.until(expiry) => anyhow::bail!("seat lease refresh overdue"),
                keep = step => if !keep? {return Ok(())}
            }
        }
    }
}

async fn next_delivery(seats: &mut BTreeMap<String, SeatRt>) -> (String, Result<Option<Delivery>>) {
    let mut next: FuturesUnordered<_> = seats
        .iter_mut()
        .filter(|(_, s)| !s.retiring)
        .map(|(name, s)| async move {
            let event = tokio::select! {
                delivery = s.inbox.next() => delivery.context("inbox ended").and_then(|d| Ok(Some(d?))),
                done = s.replays.join_next(), if !s.replays.is_empty() => {
                    done.context("replay ended").and_then(|result| result?).map(|()| None)
                }
            };
            (name.clone(), event)
        })
        .collect();
    match next.next().await {
        Some(d) => d,
        None => futures::future::pending().await,
    }
}
