mod accounts;
mod activity;
mod aside;
mod bindings;
mod bound;
mod cadence;
mod chores;
mod claims;
mod command;
mod completion;
mod deputy;
mod dispatch;
mod dispatch_hold;
mod ending;
mod events;
mod feed;
mod flow;
mod follow;
mod formatter;
mod gather;
mod give_back;
mod held;
mod host;
mod lease;
mod leaving;
mod load;
mod lock;
mod logins;
mod mend;
mod nofile;
mod note_send;
mod offer;
mod outage;
mod owner_ways;
mod passed;
mod place;
mod prepared;
mod program;
mod recovery;
mod refusals;
mod replies;
mod repositories;
mod requests;
mod resume;
mod role_service;
mod routing;
#[cfg(test)]
mod scripted;
mod seat;
mod service;
mod standby;
mod status;
mod timeline;
mod topics;
mod tuning;
mod unreported;
mod ways;
mod work;

pub use accounts::own_user;
use activity::Activity;
use anyhow::{Context, Result, ensure};
use dispatch_hold::{Hold, SeatConfig};
use futures::{Stream, StreamExt, TryStreamExt, stream::FuturesUnordered};
use hgl_ai_kit::{
    self as kit, Delivery, Doc, Draft, Hub, Message, Reply, Revision, Time, clock::utc_stamp,
    hub::new_id, redact, testing::player::Contracts,
};
pub use kit::tuning::Tuning;
use leaving::{Leaving, Stop};
use lock::{FileLock, Locks, SeatLock, Serving, TurnLock};
pub use program::Program;
use replies::Senders;
use role_service::{Job, TurnOut};
use serde::Deserialize;
use serde_json::{Value, json};
use service::RunRequest;
use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};
pub use ways::PlayedTree;

const RULES: &str = "doc.rules.rules";
/// Concurrent reads when the hub cannot batch a document listing.
const DOC_READS: usize = 32;

/// A failed batch can mean a key disappeared between listing and reading.
/// Read in order on that path, skipping vanished keys and leaving later
/// reads to the caller so a match can end the scan.
async fn scan_documents<'a>(
    hub: &'a dyn Hub,
    prefix: &str,
    reads: usize,
) -> kit::hub::Result<impl Stream<Item = kit::hub::Result<Doc>> + 'a> {
    match hub.doc_list(prefix, reads).await {
        Ok(docs) => Ok(futures::stream::iter(docs.into_iter().map(Ok)).left_stream()),
        Err(_) => {
            let keys = hub.doc_keys(prefix).await?;
            Ok(futures::stream::iter(keys)
                .then(move |key| async move { hub.doc_get(&key).await })
                .filter_map(|row| futures::future::ready(row.transpose()))
                .right_stream())
        }
    }
}

async fn documents(hub: &dyn Hub, prefix: &str, reads: usize) -> kit::hub::Result<Vec<Doc>> {
    scan_documents(hub, prefix, reads)
        .await?
        .try_collect()
        .await
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    pub host: String,
    pub roles: PathBuf,
    pub data_dir: PathBuf,
    /// The host file's `contracts`, which install writes and an older bridge of this
    /// host needs. It is not read: the program carries its own (hgl-ai#4083).
    #[serde(default, rename = "contracts")]
    pub staged: Option<serde::de::IgnoredAny>,
    /// For tests: a contracts directory in place of the program's own. No host file
    /// can set it.
    #[serde(skip)]
    pub tree: Option<PathBuf>,
    /// Legacy family/tier pins, for a fleet row without a pinned model.
    #[serde(default)]
    pub models: BTreeMap<String, BTreeMap<String, String>>,
    /// The seat adaptor's program for a runtime. Without a row, `seat-<runtime>`.
    #[serde(default)]
    pub adaptors: BTreeMap<String, PathBuf>,
    /// Serde alone does not check the rules: `load_host` goes by the kit's reader.
    #[serde(default)]
    pub tuning: Tuning,
    /// How the program reaches the hub. `Bridge::start` is given its hub.
    #[serde(default)]
    pub hub: Option<kit::settings::HubSettings>,
    /// The logins that install registered on this host, by account.
    #[serde(default)]
    pub logins: BTreeMap<String, Login>,
    /// The host file that these are of. `tuning` follows it.
    #[serde(skip)]
    pub file: Option<PathBuf>,
    /// For tests: answers a reading of a login in place of its adaptor's
    /// program. No host file can set it.
    #[serde(skip)]
    pub played: Option<Played>,
    /// For tests: answers in place of `hgl-ai tree`. No host file can set it.
    #[serde(skip)]
    pub played_tree: Option<PlayedTree>,
    /// For tests: answers in place of each other command that the bridge starts. With it
    /// no turn has a process or a socket. No host file can set it.
    #[serde(skip)]
    pub played_command: Option<PlayedCommand>,
    /// For tests: the user that the bridge runs as, in place of a lookup, which can ask a
    /// name service through a socket. No host file can set it.
    #[serde(skip)]
    pub played_user: Option<String>,
}

/// What a command says, line by line, given its first word and its request, or why it did
/// not start. That of `turn` may prepare, as a line to the turn's endpoint does. For Git
/// and the probe of the formatter they are the program and its words.
pub type PlayedCommand = Arc<dyn Fn(&str, &Value) -> std::io::Result<Vec<Value>> + Send + Sync>;

/// The exit code and the result of an adaptor's `describe` or `usage`, given
/// the bridge's host, the login and the command's words.
pub type Played = Arc<dyn Fn(&str, &Login, &[&str]) -> (i32, Value) + Send + Sync>;

/// `[bridge.logins.<account>]`, as install writes it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Login {
    pub runtime: String,
    /// The operating-system user whose login it is.
    pub user: String,
    /// Whether the adaptor could keep the login in a directory of its own as
    /// install registered it. `describe` says what holds now.
    pub login_dir: bool,
}

impl Options {
    fn own_user(&self) -> Option<String> {
        self.played_user.clone().or_else(own_user)
    }

    pub fn load() -> kit::settings::Result<Self> {
        Self::load_from(&kit::settings::default_path()?)
    }

    pub fn load_from(file: &std::path::Path) -> kit::settings::Result<Self> {
        let (opts, _) = Self::load_from_with_warnings(file)?;
        Ok(opts)
    }

    pub(crate) fn load_host(file: &std::path::Path) -> kit::settings::Result<Self> {
        let table: tuning::HostTable = kit::settings::load_from(file, "bridge")?;
        let mut opts = table.read()?;
        opts.file = Some(file.into());
        Ok(opts)
    }

    pub(crate) fn load_from_with_warnings(
        file: &std::path::Path,
    ) -> kit::settings::Result<(Self, Vec<String>)> {
        let mut opts = Self::load_host(file)?;
        let loaded = logins::load(&opts.data_dir);
        let empty = BTreeMap::new();
        let no_stamps = BTreeMap::new();
        let (merged, _) = loaded.apply(&opts.logins, &empty, &no_stamps, &empty);
        opts.logins = merged;
        Ok((opts, loaded.errors))
    }
}

#[derive(Clone)]
struct Bus {
    hub: Arc<dyn Hub>,
    contracts: Arc<Mutex<Contracts>>,
    publications: Arc<events::Publications>,
    bound: Arc<bound::Documents>,
    senders: Senders,
    /// The seat loop's hold on the hub, where a loop runs.
    link: Option<outage::Link>,
}

impl Bus {
    #[cfg(test)]
    fn test_bus() -> Bus {
        Self::test_with_state().0
    }

    #[cfg(test)]
    fn test_with_state() -> (Bus, Arc<dyn Hub>) {
        let (bus, state, _) = Self::test_hub();
        (bus, state)
    }

    #[cfg(test)]
    fn test_hub() -> (Bus, Arc<dyn Hub>, kit::hub::memory::MemoryHub) {
        let paths = [PathBuf::from("../../contracts")];
        let p = kit::testing::player::Player::new(&paths).unwrap();
        let state = p.connect(&p.identity("state"));
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        (bus, state, p.hub)
    }

    fn host(&self) -> Result<&str> {
        self.hub
            .identity()
            .strip_prefix("bridge.")
            .context("wrong bridge")
    }
    async fn record<'a>(&self, doc: &'a Document) -> Result<tokio::sync::MutexGuard<'a, Record>> {
        let mut record = doc.lock().await;
        record.reconcile(self).await?;
        Ok(record)
    }

    // On a restart the acknowledgement can be missing well past the
    // deduplication window. Check the retained event before replaying.
    async fn publish_once(&self, kind: &str, v: u32, id: &str, body: &Value) -> Result<()> {
        self.publish_about(kind, v, id, body, None).await
    }

    /// The same for an event whose envelope carries `about` (an admitted
    /// reply's ask on `evt.bridge.note`, or the admitted note's `repo`,
    /// `issue` and `pr` on `evt.bridge.turn`).
    async fn publish_about(
        &self,
        kind: &str,
        v: u32,
        id: &str,
        body: &Value,
        about: Option<&kit::About>,
    ) -> Result<()> {
        self.publish_checked(kind, v, id, body, about, None).await
    }

    async fn publish_checked(
        &self,
        kind: &str,
        v: u32,
        id: &str,
        body: &Value,
        about: Option<&kit::About>,
        seat: Option<&Record>,
    ) -> Result<()> {
        self.check(&format!("{kind}.v{v}"), body)?;
        let empty = kit::About::default();
        let about = about.filter(|a| **a != empty);
        if let Some(about) = about {
            about.check().map_err(anyhow::Error::msg)?;
        }
        // Capture the stream position before checking absence. A send
        // paused past the duplicate window must still lose to a takeover.
        loop {
            let tail = if seat.is_some() {
                Some(self.hub.events_tail().await?.seq)
            } else {
                None
            };
            let checking = self.hub.clock().now();
            if let Some(stored) = self.hub.fetch(id).await? {
                let kept = stored.env.about.as_ref().filter(|a| **a != empty);
                ensure!(
                    stored.env.kind == kind
                        && same_version(kind, stored.env.v, v)
                        && stored.body == *body
                        && kept == about,
                    "event id already used"
                );
                return Ok(());
            }
            if let Some(seat) = seat {
                // Startup has no beat deadline. An absent event can be a day
                // out of date by the time this host resumes after takeover.
                let live = self
                    .hub
                    .doc_get(&seat.name)
                    .await?
                    .context("stale seat publication")?;
                ensure!(
                    seat.current(&live).await
                        && self.hub.clock().now() - checking < chrono::Duration::minutes(1),
                    "stale seat publication"
                );
            }
            let mut draft = Draft::new(kind, body.clone()).v(v).id(id);
            if let Some(about) = about {
                draft = draft.about(about.clone());
            }
            if let Some(seq) = tail {
                draft = draft.expected_events_tail(seq);
            }
            match self.hub.publish(draft).await {
                // Another event advanced the stream. Recheck both the
                // retained end and the seat before trying a fresh sequence.
                Err(kit::HubError::Conflict { .. }) if tail.is_some() => continue,
                result => return result.map(drop).map_err(Into::into),
            }
        }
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

fn same_version(kind: &str, stored: u32, v: u32) -> bool {
    stored == v || (kind == "evt.bridge.turn" && v == 3 && stored == 2)
}

// Each mutation keeps the revision that authorized it. A lost comparison
// fences this writer, including a relay with an outstanding request.
struct Record {
    name: String,
    revision: Option<Revision>,
    value: Value,
    lease: Option<lease::Shared>,
    writing: Option<PendingWrite>,
}

struct PendingWrite {
    value: Value,
    fence_pending: bool,
}

impl Record {
    async fn renew(&mut self, bus: &Bus) -> Result<()> {
        self.reconcile(bus).await?;
        self.save(bus, self.value.clone()).await
    }

    /// The document of the seat `name`, not read yet.
    fn unknown(name: &str) -> Self {
        Self {
            name: seat::document(name),
            revision: None,
            value: Value::Null,
            lease: None,
            writing: None,
        }
    }

    // A cancelled save may still commit after the read. Fence its expected
    // revision before discarding the attempt, even for a read-only caller.
    async fn reconcile(&mut self, bus: &Bus) -> Result<()> {
        let mut lease = self.writer().await?;
        if self.writing.is_none() && lease.is_some() {
            return Ok(());
        }
        self.resolve(bus).await?;
        if let Some(writer) = &mut lease {
            writer.saved(self);
        }
        Ok(())
    }

    async fn resolve(&mut self, bus: &Bus) -> Result<()> {
        let host = bus.host()?;
        if seat::is_bound(seat::name_of(&self.name)) {
            // A bind on another host can move the seat between any two writes.
            seat::read(bus, self).await?;
            ensure!(bindings::host(&self.value) == Some(host), "seat not held");
            return Ok(());
        }
        let Some(writing) = &mut self.writing else {
            return Ok(());
        };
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

    /// The live document of a worker or a topic, for a bridge without the seat's lock: it
    /// writes nothing. The record follows it, but for an unresolved write's.
    async fn observe(&mut self, bus: &Bus) -> Result<Option<Doc>> {
        let live = bus.hub.doc_get(&self.name).await;
        let live = live.map_err(|e| seat::Unread::undecoded(&self.name, e))?;
        if let Some(live) = &live
            && self.writing.is_none()
            && Some(live.revision) > self.revision
        {
            self.revision = Some(live.revision);
            self.value = live.value.clone();
        }
        Ok(live)
    }

    /// The live value of a worker's or a topic's document, whoever holds it.
    async fn reload(&mut self, bus: &Bus) -> Result<()> {
        loop {
            let live = bus.hub.doc_get(&self.name).await;
            let live = live.map_err(|e| seat::Unread::undecoded(&self.name, e))?;
            let at = live.as_ref().map(|d| d.revision);
            if self.writing.is_some() && at.is_some() && at == self.revision {
                // The write may still land. Settle its revision first.
                match bus.put(&self.name, self.value.clone(), at).await {
                    Ok(revision) => self.revision = Some(revision),
                    Err(kit::HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            } else if let Some(live) = live.filter(|d| Some(d.revision) > self.revision) {
                self.revision = Some(live.revision);
                self.value = live.value;
            }
            self.writing = None;
            return Ok(());
        }
    }

    /// Change a bound seat's document at its live revision, again after each
    /// lost comparison, and never where it cannot be read. `change` gives none where nothing is left to do.
    async fn amend(
        &mut self,
        bus: &Bus,
        change: &(dyn Fn(&Value) -> Result<Option<Value>> + Sync),
    ) -> Result<bool> {
        loop {
            seat::read(bus, self).await?;
            let Some(next) = change(&self.value)? else {
                return Ok(false);
            };
            if self.save_if_current(bus, next).await? {
                return Ok(true);
            }
        }
    }

    async fn save(&mut self, bus: &Bus, next: Value) -> Result<()> {
        bus.check("doc.bridge.seat.v3", &next)?;
        ensure!(self.writing.is_none(), "unresolved seat write");
        let mut lease = self.writer().await?;
        if let Some(writer) = &mut lease {
            writer.pending = true;
        }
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
                if let Some(writer) = &mut lease {
                    writer.saved(self);
                }
            }
            Err(e @ (kit::HubError::Unreachable { .. } | kit::HubError::Invalid(_))) => {
                return Err(e.into());
            }
            Err(e) => {
                self.writing = None;
                if let Some(writer) = &mut lease {
                    writer.pending = false;
                }
                return Err(e.into());
            }
        }
        Ok(())
    }
}

type Document = Arc<tokio::sync::Mutex<Record>>;
struct RunningTurn {
    /// The document's turn.
    id: String,
    /// The command's turn: the run alone of a turn that a restart cut short.
    job: String,
    /// None for an owed round end that runs alone.
    delivery: Option<Delivery>,
    /// The refused Ready delivery that started a wrong-branch mend turn.
    mend: Option<Delivery>,
    /// The other notes of a turn on workers' lines ([`gather`]).
    more: Vec<Delivery>,
    /// The topic whose session runs, for a control seat's turn on a task.
    topic: Option<Document>,
    /// The task tree that a topic's turn has to itself, as a worker's has.
    claims: Option<String>,
    /// The account that it was admitted under. Null where it has none.
    login: Value,
    /// The seat was moved since, also where it is back by now ([`place`]).
    moved: bool,
    decision: mpsc::Sender<Value>,
    warning: Arc<Mutex<Option<String>>>,
    ending: bool,
}

impl RunningTurn {
    /// A turn of its own document, with no note.
    #[cfg(test)]
    fn played(id: &str, decision: mpsc::Sender<Value>) -> Self {
        Self {
            id: id.into(),
            job: id.into(),
            delivery: None,
            mend: None,
            more: Vec::new(),
            topic: None,
            claims: None,
            login: Value::Null,
            moved: false,
            decision,
            warning: Default::default(),
            ending: false,
        }
    }

    fn deliveries(&self) -> impl Iterator<Item = &Delivery> {
        self.delivery.iter().chain(&self.more)
    }

    fn deliveries_mut(&mut self) -> impl Iterator<Item = &mut Delivery> {
        self.delivery.iter_mut().chain(&mut self.more)
    }
}

struct SeatRt {
    cfg: SeatConfig,
    keeper: Option<lease::Keeper>,
    _lock: Serving,
    activity: Activity,
    /// What it last stated of itself, as [`SeatRt::beat`] compares it, and when.
    said: Option<(Value, Time)>,
    doc: Document,
    topics: BTreeMap<String, Document>,
    /// The topics whose documents cannot be read, opened again at each beat.
    unread: BTreeMap<String, seat::Unread>,
    /// The ended turns of those topics, whose ends are written once they can be.
    ends: BTreeMap<String, (RunningTurn, TurnOut)>,
    /// Its own document cannot be read ([`aside`]).
    held: Option<seat::Unread>,
    /// It could be read again, and has no more the turn that runs here.
    renewed: bool,
    inbox: kit::Deliveries,
    replays: requests::Replays,
    owed: held::Owed,
    gather: gather::Gather,
    pending: VecDeque<Delivery>,
    known: passed::Known,
    /// The deputy's alone ([`deputy`]).
    desk: deputy::Desk,
    running: Option<RunningTurn>,
    /// The result of the running turn, whose end is still to be written.
    done: Option<TurnOut>,
    retiring: bool,
}

#[derive(Default)]
struct RunState {
    workers: Option<kit::Held>,
    discovering: bool,
    maintenance: std::collections::VecDeque<String>,
    worker_until: Option<Time>,
    proof_after: Option<String>,
    proof_turn: bool,
    revision: u64,
    rules: Value,
    invalid: bool,
    rules_error: Option<String>,
    model_pins: BTreeMap<String, BTreeMap<String, String>>,
    local_tuning: Option<Tuning>,
    configured_volumes: u32,
    limits: tuning::Limits,
    sweep: tuning::Sweep,
    hosts: kit::fleet::Hosts,
    offer: offer::State,
    holds: Vec<Hold>,
    /// Where the coordinator says that the standing roles serve.
    places: place::Places,
    stopped: bool,
    /// This bridge was told to stop, and only ends its last turns ([`leaving`]).
    leaving: bool,
    tuning: Tuning,
    /// The asks whose askers know that no report came ([`unreported`]).
    told: std::collections::BTreeSet<String>,
    /// What was read of the logins here, for the check before a turn.
    logins: accounts::Shown,
    /// The repositories of the context layers in the rules, for health.
    repositories: repositories::Named,
    flow: flow::Shown,
    unavailable: Vec<SeatConfig>,
    retiring_docs: Vec<String>,
    /// The documents of seats that are not served here and left sessions here ([`deputy`]).
    left_behind: std::collections::BTreeSet<String>,
    /// The seats that are held as their documents cannot be read. A worker followed
    /// here and a served seat's topics keep their own.
    unread: BTreeMap<String, seat::Unread>,
    retirements: tokio::task::JoinSet<(String, Result<()>)>,
}

type Turns = tokio::task::JoinSet<(String, Result<TurnOut>)>;

pub struct Bridge {
    opts: Options,
    bus: Bus,
    boot: service::Boot,
    seats: BTreeMap<String, SeatRt>,
    bound: BTreeMap<String, bound::Bound>,
    /// Seats that could not be followed, looked at again at each beat.
    astray: std::collections::BTreeSet<String>,
    /// Binds whose outcome a failure left unknown, asked again at each beat.
    binds: Vec<RunRequest>,
    /// Refused Ready events whose worker could not be read yet, retried on the next beat.
    unrouted_mends: VecDeque<Delivery>,
    chores: chores::Chores,
    state: RunState,
    turns: Turns,
    drain: service::Drain,
    shown: tuning::Shown,
    waiting: passed::Waiting,
    accounts: accounts::Accounts,
    /// The claims on trees that turns cut short left here.
    claims: claims::Claims,
}

impl Bridge {
    /// The caller supplies the boot as for kit Service::boot. A restart of
    /// this process is not a new boot. `boot_id` is from `way::boot_id`: it tells the
    /// boot also after the clock was set, which changes `boot`.
    pub async fn start(
        hub: Arc<dyn Hub>,
        opts: Options,
        boot: Time,
        boot_id: Option<String>,
    ) -> kit::hub::Result<kit::Running> {
        Ok(service::start(hub, opts, service::Boot::new(boot, boot_id))
            .await?
            .running)
    }

    /// Take `bridge.lock` of the data directory, as a standby while another bridge has
    /// it. Then serve until `stop`, or until the seat loop or the request service ends,
    /// which is an error: nothing here starts them again. A stop lets go of each seat
    /// with no turn and of `bridge.lock`, and returns once the running turns have ended.
    pub async fn serve(
        hub: Arc<dyn Hub>,
        opts: Options,
        boot: Time,
        boot_id: Option<String>,
        stop: impl Future<Output = ()>,
    ) -> Result<()> {
        Self::serve_signals(hub, opts, boot, boot_id, futures::stream::once(stop)).await
    }

    /// The same, with each signal to stop: the second one cuts the running turns short.
    pub async fn serve_signals(
        hub: Arc<dyn Hub>,
        opts: Options,
        boot: Time,
        boot_id: Option<String>,
        signals: impl Stream<Item = ()>,
    ) -> Result<()> {
        let boot = service::Boot::new(boot, boot_id);
        Self::serve_with(&mut Locks::default(), hub, opts, boot, signals).await
    }

    /// The same, with the locks left in `locks`: what is cut short here ends only with the caller's
    /// runtime, and the next bridge must not recover it before.
    async fn serve_with(
        locks: &mut Locks,
        hub: Arc<dyn Hub>,
        opts: Options,
        boot: service::Boot,
        signals: impl Stream<Item = ()>,
    ) -> Result<()> {
        tokio::pin!(signals);
        locks.serving = {
            let stop = service::asked(&mut signals);
            tokio::pin!(stop);
            standby::lock(&hub, &opts, &boot, &mut stop).await?
        };
        if locks.serving.is_none() {
            return Ok(());
        }
        service::serve(locks, hub, opts, boot, signals).await
    }

    async fn serve_inbox(
        &mut self,
        mut rules: kit::Revisions,
        mut requests: mpsc::Receiver<RunRequest>,
        mut stops: mpsc::Receiver<Stop>,
    ) -> Result<Option<Leaving>> {
        let clock = self.bus.hub.clock();
        let mut forwarded = self
            .bus
            .hub
            .doc_watch(&routing::mailbox(&self.opts.host))
            .await?;
        // What the bridge before this one says of its last turns.
        let mut last_turns = self
            .bus
            .hub
            .doc_watch(&accounts::last_turns(&self.opts.host))
            .await?;
        // Open before the first read of what it watches.
        let mut places = self.bus.hub.doc_watch_all(place::PLACES).await?;
        // A stop during the start ends it, as a crash does.
        let start = async {
            // A host can restart before the rules document exists. Recover
            // saved decisions without inferring that a pending hold was cleared.
            let inventory = self.find_bound().await?;
            self.read_places().await?;
            let ruled = self.bus.hub.doc_get(RULES).await?.is_some();
            if !ruled {
                self.state.invalid = true;
                self.recover_retired().await?;
                self.reconcile().await?;
            } else {
                // A worker's recovery reads the rules: the family of its model.
                self.reload(rules.next().await.context("rules watch ended")??)
                    .await?;
                self.recover_retired().await?;
            }
            self.track_inventory(inventory).await;
            if ruled {
                // As after the loop's first step: the rules are read.
                self.reconcile().await?;
            }
            // Notes for workers cleared here after their own inbox closed.
            let filters = kit::hub::SeatKind::Worker.note_filters();
            let late = self
                .bus
                .hub
                .consume("late-notes", &filters)
                .await
                .map_err(anyhow::Error::from)?;
            let refused = self
                .bus
                .hub
                .consume(mend::DURABLE, &[mend::REFUSED.into()])
                .await
                .map_err(anyhow::Error::from)?;
            Ok::<_, anyhow::Error>((late, refused))
        };
        let (mut late, mut refused) = tokio::select! {
            biased;
            Some(Stop::Leave(done)) = stops.recv() => {
                self.step_down(&mut requests).await;
                let _ = done.send(());
                let beat = clock.now();
                return Ok(Some(Leaving {
                    mailbox: forwarded,
                    stops,
                    beat,
                }));
            }
            streams = start => streams?,
        };
        let mut beat = clock.now() + tuning::beat();
        let mut follows = follow::Watch::default();
        let mut check = service::RulesCheck::default();
        // Control seats wait out a short outage. Workers retry at a beat.
        let bus = self.bus.waiting();
        let link = self.bus.link.clone().context("no link to the hub")?;
        link.serves();
        let mut after_beat = false;
        loop {
            let expiry = bound::Leases::cutoff(beat);
            let leases = bound::Leases::new(beat, expiry);
            link.runs(self.runs_turn());
            let progress = outage::Step::new(&link);
            let give_turn = std::mem::take(&mut after_beat);
            // An event immediately after a long refresh shares the
            // remainder of that pass, even if the timer is already due.
            if !give_turn {
                self.state.worker_until = Some(self.worker_deadline(beat, expiry));
            }
            let step = async {
                let mut beaten = false;
                tokio::select! {
                    biased;
                    // A stop: what no turn has here goes back to the hub.
                    Some(Stop::Leave(done)) = stops.recv() => {
                        progress.at("stepping down");
                        self.step_down(&mut requests).await;
                        return Ok(Flow::Leave(done));
                    }
                    () = tuning::wait_beat(&*clock,beat,give_turn) => {
                        after_beat=true;
                        beaten = true;
                        self.refresh_logins();
                        progress.at("refreshing control seats");
                        let until = self.refresh_for_workers(&bus, clock.now() + tuning::beat(), &leases).await?;
                        progress.at("refreshing workers");
                        self.state.worker_until = Some(until);
                        // If maintenance used the whole allowance and proofs
                        // still wait, give them the next beat. Never defer
                        // maintenance for two consecutive beats.
                        if self.state.proof_after.is_some() && !self.state.proof_turn {
                            self.state.proof_turn = true;
                        } else {
                            self.state.proof_turn = false;
                            self.worker_pass(&leases, until, false).await?;
                        }
                        self.renew_due(Some(&leases)).await?;
                        follows.beat();
                        progress.at("checking reports");
                        self.tell_unreported().await;
                        progress.at("retrying bindings");
                        self.retry_binds().await;
                        self.route_mends().await;
                        self.claims.again(&self.bus);
                        if !self.state.invalid {
                            let waiting = std::mem::take(&mut self.state.unavailable);
                            progress.at("taking seats");
                            self.take_seats(waiting).await?;
                        }
                        progress.at("recovering retired seats");
                        self.recover_retired().await?;
                        progress.at("listing waiting notes");
                        self.list_waiting().await;
                    }
                    // Before anything that lets a note start.
                    next = last_turns.next() => {
                        self.accounts.heard(next.context("last turns closed")??.value);
                    }
                    next = rules.next() => {
                        progress.at("reloading rules");
                        self.reload(next.context("rules watch ended")??).await?;
                        progress.at("recovering retired seats");
                        self.recover_retired().await?;
                        progress.at("listing waiting notes");
                        self.list_waiting().await;
                    }
                    next = places.next() => {
                        progress.at("updating places");
                        if self.moved(next.context("places watch ended")??).await? {
                            progress.at("recovering retired seats");
                            self.recover_retired().await?;
                            progress.at("listing waiting notes");
                            self.list_waiting().await;
                        }
                    }
                    Some(completed) = self.turns.join_next(), if !self.turns.is_empty() => {
                        progress.at("finishing a turn");
                        self.turn_over(&bus, completed?).await?;
                    }
                    // A reply that waits for the history of its work can be proven now.
                    () = self.bus.bound.kin.moved() => {}
                    // A login that was read may let a note that waits start.
                    () = self.state.logins.changed() => {}
                    Some(done) = self.chores.join_next() => {
                        let (name, done) = done?;
                        progress.at("finishing a chore");
                        self.finish_chore(&name, done).await;
                    }
                    step = self.claims.next() => self.claim_step(step?),
                    Some(retired) = self.state.retirements.join_next() => {
                        let (key, result) = retired?;
                        if let Err(error) = result {
                            tracing::warn!("retirement of {key} still pending: {error}");
                            self.state.retiring_docs.push(key);
                        }
                    }
                    () = follows.next(&self.bus) => {}
                    next = forwarded.next() => {
                        progress.at("handling forwarded mail");
                        self.forwarded(next.context("mailbox closed")??).await?;
                    }
                    r = requests.recv() => {
                        progress.at("answering a request");
                        let Some(r) = r else {return Ok(Flow::Over)};
                        if r.msg.env.kind == "req.bridge.bind" {
                            match self.bind(&r.msg).await {
                                Ok(reply) => {
                                    let _ = r.reply.send(Some(reply));
                                }
                                Err(error) => {
                                    tracing::warn!("bind {} is asked again: {error:#}", r.msg.env.id);
                                    self.binds.push(r);
                                }
                            }
                        } else {
                            let reply = self.answer_run(&r.msg, r.seat.as_deref()).await;
                            let _ = r.reply.send(reply);
                        }
                    }
                    (name, step) = bound::next(&mut self.bound) => {
                        progress.at("handling a worker");
                        self.step_bound(&name, step).await;
                    }
                    d = late.next() => {
                        progress.at("handling a late note");
                        let d = d.context("late inbox ended")??;
                        let (data, again) = (&self.opts.data_dir, self.state.tuning.late_note());
                        if let Err(error) = bound::late(&self.bus, data, d, again).await {
                            tracing::warn!("a late note waits: {error:#}");
                            self.track_unread(&error).await;
                        }
                    }
                    d = refused.next() => {
                        progress.at("handling a refused Ready");
                        let d = d.context("refused Ready stream ended")??;
                        self.on_refused(d).await;
                    }
                    (name, d) = next_delivery(&mut self.seats) => {
                        progress.at("handling a control note");
                        let seat = self.seats.get_mut(&name).unwrap();
                        let taken = match d {
                            Ok(Some(d)) => seat.on_delivery(&bus, d).await,
                            Ok(None) => Ok(()),
                            Err(error) => Err(error),
                        };
                        if let Err(error) = taken {
                            seat.failed(&bus, error).await?;
                        }
                    }
                }
                progress.at("dispatching follow-ups");
                follows.dispatch(self).await;
                self.bus.bound.kin.pass();
                progress.at("reconciling seats");
                self.reconcile_with(Some(&leases), &mut check).await?;
                if beaten {
                    beat = clock.now() + tuning::beat();
                }
                Ok::<_, anyhow::Error>(Flow::On)
            };
            let flow = progress.run(&link, step).await?;
            match flow {
                Flow::On => {}
                Flow::Over => return Ok(None),
                Flow::Leave(done) => {
                    drop(late);
                    drop(refused);
                    let _ = done.send(());
                    return Ok(Some(Leaving {
                        mailbox: forwarded,
                        stops,
                        // At once: a turn's end that could not be written is tried again.
                        beat: clock.now(),
                    }));
                }
            }
        }
    }
}

/// What the seat loop does after a step.
enum Flow {
    On,
    /// Nobody asks this loop any more.
    Over,
    /// It was told to stop, and has let go of its idle seats.
    Leave(oneshot::Sender<()>),
}

impl Bridge {
    /// Write the end of a turn whose command is over.
    async fn turn_over(&mut self, bus: &Bus, (name, out): (String, Result<TurnOut>)) -> Result<()> {
        let spent = out.as_ref().is_ok_and(|out| out.outcome == "quota");
        let now = self.bus.hub.clock().now();
        let login = self.login_of_turn(&name);
        // Before its end is out: the next bridge reads the logins now.
        if self.state.leaving
            && let Err(error) = accounts::tell(bus, &login, now, spent).await
        {
            tracing::warn!("the next bridge does not hear of a turn's login: {error:#}");
        }
        self.accounts.turn_ended(&login, spent.then_some(now));
        if self.bound.contains_key(&name) {
            self.finish_bound(&name, out).await;
        } else if let Some(seat) = self.seats.get_mut(&name)
            && let Err(error) = seat.finish(bus, out).await
        {
            seat.failed(bus, error).await?;
        }
        self.update_offer();
        Ok(())
    }

    /// Return every note that is held, those of the running turns too.
    async fn give_back(&mut self) {
        let mut held = Vec::new();
        for seat in self.seats.values_mut() {
            held.extend(seat.give_up());
        }
        for bound in self.bound.values_mut() {
            held.extend(bound.give_up());
        }
        held.extend(self.unrouted_mends.drain(..));
        leaving::return_notes(held, self.state.tuning.return_after()).await;
    }

    /// The login that the turn of a seat here was admitted under. A bind can have given
    /// the seat another one since.
    fn login_of_turn(&self, name: &str) -> Value {
        let bound = self.bound.get(name).and_then(|b| b.running.as_ref());
        let run = bound.or_else(|| self.seats.get(name)?.running.as_ref());
        run.map_or(Value::Null, |run| run.login.clone())
    }

    /// A bind whose outcome is unknown is decided again from the document. At
    /// its deadline it is answered by what the document shows.
    async fn retry_binds(&mut self) {
        let now = self.bus.hub.clock().now();
        for r in std::mem::take(&mut self.binds) {
            match self.bind(&r.msg).await {
                Ok(reply) => {
                    let _ = r.reply.send(Some(reply));
                }
                Err(error) if r.msg.env.until.is_none_or(|t| t <= now) => {
                    let why = seat::Unread::of(&error).map_or(String::new(), |u| format!(": {u}"));
                    let reply = match service::bind_written(&self.bus, &r.msg).await {
                        Ok(true) => Reply::done(),
                        _ => Reply::refused(format!(
                            "the outcome is not known: ask again for step {}{why}",
                            r.msg.body["step"]
                        )),
                    };
                    let _ = r.reply.send(Some(reply));
                }
                Err(error) => {
                    tracing::warn!("bind {} is asked again: {error:#}", r.msg.env.id);
                    self.binds.push(r);
                }
            }
        }
    }
}

async fn next_delivery(seats: &mut BTreeMap<String, SeatRt>) -> (String, Result<Option<Delivery>>) {
    let mut next: FuturesUnordered<_> = seats
        .iter_mut()
        .filter(|(_, s)| !s.retiring && s.held.is_none())
        .map(|(name, s)| async move {
            let event = tokio::select! {
                delivery = s.inbox.next() => delivery.context("inbox ended").and_then(|d| Ok(Some(d?))),
                done = s.replays.join_next(), if !s.replays.is_empty() => {
                    done.context("replay ended").and_then(|result| result?).map(|()| None)
                }
                tick = s.gather.next() => tick,
            };
            (name.clone(), event)
        })
        .collect();
    match next.next().await {
        Some(d) => d,
        None => futures::future::pending().await,
    }
}

include!("../../../ci/v3-unit.rs");
