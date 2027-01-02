//! Runs a unit that is a service: connect, `evt.<unit>.up`, `req.<unit>.health` and
//! `req.<unit>.override` with the unit's own ways and the two that every service has
//! (`skip`, `unskip`). Keeps `doc.<unit>.aside.<id>`, publishes `evt.<unit>.override`
//! and records each override once for its id in `doc.<unit>.override.<id>`. Its first
//! write for an override, before anything is done, is `doc.<unit>.override-claim.<id>`.
//! While it runs it writes `doc.<unit>.alive.<host>` (`alive`). It tells systemd or the
//! Windows service control manager once it is ready (`ready`).
//!
//! A message that the unit cannot get past stays where it is and is tried again on the
//! hub's clock, so nothing behind it is lost; `skip` sets it aside (v2's dead-letter
//! `term` with the message kept, `crates/bus/src/inbox_release.rs`) and the unit goes
//! on. The build stamp, the start time and the stop between units of work are v2's
//! (`crates/bus/src/upgrade.rs`).

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};

use crate::clock::{Clock, UtcClock, utc_stamp, whole_second_up};
use crate::hub::ack_wait;
use crate::hub::predecessor::Former;
use crate::hub::returns::Returns;
use crate::hub::{
    self, Answer, Deliveries, Delivery, Doc, Draft, Hub, HubError, Message, Place, ReplyTarget,
    Result, Revision, Revisions, Seat, SendReceipt, binding, is_host, is_id, new_id,
};
use crate::journal::{Cause, Lane};
use crate::settings;
use crate::way::{
    self, Alive, Aside, Changed, Check, Claim, InParts, LATE, NO_REASON, Outcome, Override, Part,
    Record, Reply, SKIP, Side, Sign, Taken, UNSKIP, Up, WayOutcome, short_refusal, short_way,
};

pub(crate) mod alive;
mod bucket;
mod cost;
mod keep;
mod lanes;
mod open_files;
mod ready;
#[cfg(any(windows, test))]
pub mod scm;
mod standby;
mod stopping;

pub use cost::{Cost, Worked};
pub(crate) use ready::omit_socket;
pub use ready::{take_socket, tell_ready};
pub use stopping::asked;

/// Deploy builds supply the full commit. Cargo tracks this input without consulting Git.
pub const BUILD_COMMIT: Option<&str> = {
    let commit = option_env!("HGL_AI_BUILD_COMMIT");
    if let Some(sha) = commit {
        assert!(is_head(sha), "HGL_AI_BUILD_COMMIT must be 40 hex digits");
    }
    commit
};

const fn is_head(sha: &str) -> bool {
    let b = sha.as_bytes();
    if b.len() != 40 {
        return false;
    }
    let mut i = 0;
    while i < b.len() {
        if !matches!(b[i], b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
        i += 1;
    }
    true
}

/// A unit's version: its package's, with the stamped build's commit abbreviated.
pub fn version(package: &str, commit: Option<&str>) -> String {
    match commit {
        Some(sha) => format!("{package} ({})", &sha[..12]),
        None => package.into(),
    }
}

/// Captured on entry to the binary, shared by all its lanes and heartbeats.
pub fn started_at() -> &'static str {
    static START: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    START.get_or_init(|| utc_stamp(UtcClock.now()))
}

/// The units of work a daemon finishes before it stops: a delivery and its
/// acknowledgement. Each holds [`Quiesce::unit`] while it runs and lets it go before it
/// waits for the next; [`until_stopped`] waits for the running ones and keeps new ones
/// from starting.
#[derive(Debug, Default)]
pub struct Quiesce(tokio::sync::RwLock<()>);

impl Quiesce {
    /// Held while one unit of work runs; waits while the daemon is stopping.
    pub async fn unit(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.0.read().await
    }
}

/// Run `work` until `stop`; then until no unit of `gate` runs, and drop `work` there,
/// between its units. `None`: stopped; `Some`: `work` ended on its own first.
pub async fn until_stopped<T>(
    gate: &Quiesce,
    work: impl Future<Output = T>,
    stop: impl Future<Output = ()>,
) -> Option<T> {
    let idle = async {
        stop.await;
        tracing::info!("stopping once the running work is done");
        // Fair: once queued, no new unit starts before the running ones end.
        gate.0.write().await
    };
    tokio::select! {
        // The stop first: work that is ready too would begin its next unit.
        biased;
        _idle = idle => None,
        out = work => Some(out),
    }
}

/// What a unit did with one message it consumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handled {
    /// Done: its result is published.
    Done,
    /// A message the unit does not accept, which it reads past: a `bad` example.
    Refused(String),
    /// It cannot get past it now. It stays, and is tried again.
    Stuck(String),
}

/// What the kit gives a unit with each call.
#[derive(Clone)]
pub struct Ctx {
    pub unit: String,
    pub hub: Arc<dyn Hub>,
}

/// A unit's own part of a service. The kit does the rest.
#[async_trait]
pub trait Unit: Send + Sync + 'static {
    /// Checks of the unit's own, after the kit's. Until the service manager is told that the
    /// unit is ready, they are also asked while one of the unit's other calls runs.
    async fn checks(&self, _ctx: &Ctx) -> Vec<Check> {
        Vec::new()
    }

    /// Whether this process still has to take over from an older one of its unit on the same
    /// host (`health.v1` `standby`). `None` leaves the field out, which is right for every
    /// unit without same-host takeover, including one under [`Service::standby`].
    fn standby(&self) -> Option<bool> {
        None
    }

    /// One message that the service consumes. It may come twice: key the work by its id.
    /// Given by an `unskip`, an effect that the hub applies late may land after another
    /// attempt took it over; the same keying covers it.
    async fn handle(&self, _ctx: &Ctx, msg: &Message) -> Handled {
        Handled::Refused(format!("{} is not read here", msg.env.kind))
    }

    /// The lane of a message. `None`: the unit's one shared lane. It writes nothing.
    async fn lane(&self, _ctx: &Ctx, _msg: &Message) -> Result<Option<String>> {
        Ok(None)
    }

    /// One entry of a lane. The default hands a message to [`Self::handle`], as today.
    async fn step(&self, ctx: &Ctx, _lane: &Lane, cause: &Cause) -> Handled {
        match cause {
            Cause::Message(msg) => self.handle(ctx, msg).await,
            _ => Handled::Refused("this unit handles messages only".into()),
        }
    }

    /// Read only. For a shared request on a per-host unit, return the host
    /// that should act, or None to act here. Runs before the deadline check, and again
    /// where the host first chosen is away and has not taken the request: that one again
    /// refuses it.
    /// The kit never asks this of a named request, health or override.
    async fn request_host(&self, _ctx: &Ctx, _msg: &Message) -> Result<Option<String>> {
        Ok(None)
    }

    /// One request of the unit's own, `req.<unit>.<name>`. It may come twice, and again
    /// after its `until` where it was first given in time, unless it only reads
    /// ([`Service::read_only`]): key the work by its id, and answer what was done.
    /// [`Message::accepted_at`] gives the REQ record's original hub time, and
    /// [`Message::original_accepted_at`] that of the request before it was passed here.
    /// Order requests by `msg.place.seq`, even when times tie or go backwards.
    async fn request(&self, _ctx: &Ctx, msg: &Message) -> Reply {
        Reply::refused(format!("{} is not a request of this unit", msg.env.kind))
    }

    /// Publish a reply. Units that reclaim reply data can track the write through completion.
    async fn answer(&self, ctx: &Ctx, msg: &Message, reply: Reply) -> Result<()> {
        ctx.hub.answer(msg, reply.body(&msg.env.id)).await
    }

    /// Publish a reply, or return false to give back just this delivery for retry.
    async fn answer_or_later(&self, ctx: &Ctx, msg: &Message, reply: Reply) -> Result<bool> {
        self.answer(ctx, msg, reply).await.map(|()| true)
    }

    /// Choose the reply to a read-only request after its deadline. `None` uses the kit's
    /// late refusal.
    fn late_request(&self, _msg: &Message) -> Option<Reply> {
        None
    }

    /// One of the unit's own ways out, as its card lists them, for the override request
    /// `req`: its envelope's `id` and `sender`, and `ov`, its body, checked. It may run
    /// twice for one request id, so a way that writes names `req.env.id` in its write, by
    /// the kit's put-if-revision; a way that obeys only some senders checks
    /// `req.env.sender`.
    async fn way(&self, _ctx: &Ctx, _req: &Message, ov: &Override) -> WayOutcome {
        WayOutcome::Refused(format!("{} is not a way of this unit", ov.way))
    }

    /// [`Self::way`], for a unit with a way that may have to wait: `None`, not yet. The
    /// kit calls this one. After `None` it writes no record and sends no reply, and asks
    /// again under the same request after [`Service::retry`], also once the request's
    /// `until` is over and after a restart, until the way is done or refused. The
    /// unit's other requests do not wait for it. Nothing else ends it: a way that
    /// answers `None` says itself when it gives up.
    async fn way_or_later(&self, ctx: &Ctx, req: &Message, ov: &Override) -> Option<WayOutcome> {
        Some(self.way(ctx, req, ov).await)
    }
}

/// What a running service has done, for a test to wait on. Each list keeps the last
/// [`Service::history`] entries only, so a service that runs long holds no more.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    /// Each consumed message's place, id and what the unit did, in order.
    pub handled: Vec<(Place, String, Handled)>,
    /// Each run of [`Unit::handle`] with what it cost, in order: a message tried again has
    /// one for each try, and one that the kit settled without the unit has none.
    pub worked: Vec<Worked>,
    /// The message that the unit cannot get past, with why.
    pub stuck: Option<(String, String)>,
    /// Each held lane, by key, with why.
    pub held_lanes: BTreeMap<String, String>,
    /// The ids of the requests answered.
    pub answered: Vec<String>,
    /// The places of the requests that the kit cannot read: acknowledged, unanswered.
    pub unread: Vec<Place>,
    /// Original and destination places of requests passed to another instance, once for each
    /// destination. An original stays at the hub until that instance has taken its copy.
    pub passed: Vec<(Place, Place)>,
    /// The place of each request settled: answered, passed on, moved to another instance
    /// before this one took it, or unread.
    pub settled: Vec<Place>,
    /// The ids of deliveries returned for retry. A reply can be deferred by
    /// [`Unit::answer_or_later`], and an override can wait for its claim or way.
    pub deferred: Vec<String>,
    /// How many reads of the bucket's size for `health` have ended, answered or failed.
    pub bucket_reads: u64,
}

impl Status {
    fn trim(&mut self, keep: usize) {
        fn last<T>(v: &mut Vec<T>, keep: usize) {
            if v.len() > keep {
                v.drain(..v.len() - keep);
            }
        }
        last(&mut self.handled, keep);
        last(&mut self.worked, keep);
        last(&mut self.answered, keep);
        last(&mut self.unread, keep);
        last(&mut self.passed, keep);
        last(&mut self.settled, keep);
        last(&mut self.deferred, keep);
    }
}

/// A service, before it starts.
pub struct Service {
    unit: String,
    version: String,
    hub: Arc<dyn Hub>,
    filters: Vec<String>,
    start_back: Option<crate::StartBack>,
    ways: Vec<String>,
    read_only: Vec<String>,
    addressed_only: bool,
    overrides: Vec<u32>,
    boot: Option<crate::Time>,
    boot_id: Option<String>,
    host: Option<String>,
    started: Option<crate::Time>,
    retry: Option<chrono::Duration>,
    lanes_at_once: Option<usize>,
    lane_warn: Option<usize>,
    history: usize,
    host_file: Option<PathBuf>,
    notify: Option<ready::Target>,
    standby: Option<watch::Receiver<bool>>,
}

impl Service {
    pub fn new(unit: &str, version: &str, hub: Arc<dyn Hub>) -> Self {
        Self {
            unit: unit.to_owned(),
            version: version.to_owned(),
            hub,
            filters: Vec::new(),
            start_back: None,
            ways: Vec::new(),
            read_only: Vec::new(),
            addressed_only: false,
            overrides: vec![V],
            boot: None,
            boot_id: None,
            host: way::host(),
            started: None,
            retry: None,
            lanes_at_once: None,
            lane_warn: None,
            history: 1024,
            host_file: settings::process_path().ok(),
            notify: ready::target(),
            standby: None,
        }
    }

    /// The events and notes the unit reads, under the durable name of the unit.
    pub fn consume(mut self, filters: &[&str]) -> Self {
        self.filters = filters.iter().map(|f| (*f).to_owned()).collect();
        self
    }

    /// Bound initial event replay when a configured peer on this platform
    /// already has a reader. Without this setting a new name reads all events.
    pub fn start_back(mut self, start: crate::StartBack) -> Self {
        self.start_back = Some(start);
        self
    }

    /// The unit's own ways, as its card lists them.
    pub fn ways(mut self, ways: &[&str]) -> Self {
        self.ways = ways.iter().map(|w| (*w).to_owned()).collect();
        self
    }

    /// The unit's own requests that only read, by the name after `req.<unit>.` (none by
    /// default): one changes nothing, however often it is asked. The kit keeps no document
    /// of it. Taken in time, each delivery goes to [`Unit::request`]. A late delivery goes
    /// to [`Unit::late_request`], including after an earlier in-time delivery. The default
    /// late refusal preserves a reply already stored for the request.
    /// Reads may finish out of order. Each name has up to sixteen deliveries in flight
    /// alongside the serial service. Excess deliveries return to the hub for retry
    /// with at least one second of delay, even when the service retries immediately.
    pub fn read_only(mut self, requests: &[&str]) -> Self {
        self.read_only = requests.iter().map(|r| (*r).to_owned()).collect();
        self
    }

    /// Take only the requests that name this host or were passed to it, `health` and
    /// `override` too. For an instance that cannot do the unit's ordinary work: it neither
    /// claims nor delays a shared request, which stays at the hub for the others. The hub
    /// identity must be per host.
    pub fn addressed_only(mut self) -> Self {
        self.addressed_only = true;
        self
    }

    /// The major versions of `override.<unit>.v<N>` that the unit's `unit.toml` provides:
    /// its `req.<unit>.override` is read at each, and refused at any other (v1 by
    /// default).
    pub fn override_versions(mut self, versions: &[u32]) -> Self {
        self.overrides = versions.to_vec();
        self
    }

    /// The host's boot and name, in place of reading them. Its `up` then has a `boot_id`
    /// only where [`Self::boot_id`] gives one.
    pub fn boot(mut self, boot: crate::Time, host: Option<&str>) -> Self {
        self.boot = Some(boot);
        self.host = host.map(str::to_owned);
        self
    }

    /// Which boot of the host it is, in place of reading it ([`way::boot_id`]).
    pub fn boot_id(mut self, id: &str) -> Self {
        self.boot_id = Some(id.to_owned());
        self
    }

    /// When the binary started, in place of [`started_at`].
    pub fn started(mut self, at: crate::Time) -> Self {
        self.started = Some(at);
        self
    }

    /// How long a stuck message, a deferred reply, or an override left waiting takes
    /// before it is tried again, on the hub's clock, in place of `[kit] retry`.
    pub fn retry(mut self, every: chrono::Duration) -> Self {
        self.retry = Some(every);
        self
    }

    /// How many lanes run steps at once, in place of `[kit] lanes_at_once` (default 1).
    pub fn lanes_at_once(mut self, at_once: usize) -> Self {
        self.lanes_at_once = Some(at_once);
        self
    }

    /// Open lane count above which `health` warns, in place of `[kit] lane_warn`.
    pub fn lane_warn(mut self, warn: usize) -> Self {
        self.lane_warn = Some(warn);
        self
    }

    /// How many entries each list of [`Status`] keeps (1024).
    pub fn history(mut self, keep: usize) -> Self {
        self.history = keep;
        self
    }

    /// The host file whose `[kit]` the service reads, in place of the process's own
    /// ([`settings::process_path`]).
    pub fn host_file(mut self, path: &std::path::Path) -> Self {
        self.host_file = Some(path.to_owned());
        self
    }

    /// The socket of the service manager, in place of the process's own `NOTIFY_SOCKET`. It
    /// gets `READY=1` once the service takes its requests and no check of its health fails.
    pub fn notify_socket(mut self, name: &OsStr) -> Self {
        self.notify = Some(ready::Target::Socket(name.to_owned()));
        self
    }

    /// Start beside the service that this one replaces. Until `open` is true it takes no
    /// work: it publishes `up`, answers `health` with the check `standby` and the unit's
    /// own, gives every other request that it can read back to the hub, and opens no consumer of
    /// events. A request given back comes again after the live rule `kit.return_after_s` of the
    /// host, or where there is none after `[kit] return_after_s` of the host file. Once seen
    /// true it stays open. A sender that is dropped before that leaves it a standby.
    pub fn standby(mut self, open: watch::Receiver<bool>) -> Self {
        self.standby = Some(open);
        self
    }

    /// Take the requests, publish `up` and run until stopped or the hub's streams end.
    /// First it raises this process's soft limit on open files (kit/README.md, "Open files").
    pub async fn start<U: Unit>(mut self, unit: U) -> Result<Running> {
        let open_files = open_files::OpenFiles::raise();
        let ctx = Ctx {
            unit: self.unit.clone(),
            hub: self.hub.clone(),
        };
        let waits = keep::Waits::read(self.host_file.clone());
        let timing = self.hub.kit_timing();
        let standby = self.standby.take();
        let standby =
            standby.map(|open| standby::Standby::new(open, self.host_file.clone(), timing.clone()));
        let standby = standby.filter(|s| !s.is_open());
        let former = Former::default();
        let (requests, messages) = settings::SERVICE_TIMING
            .scope(timing.clone(), async {
                let requests = match self.addressed_only {
                    true => self.hub.addressed_requests(&self.unit),
                    false => self.hub.requests(&self.unit),
                };
                let requests = ack_wait::of(waits.ack_wait, requests).await?;
                let requests = match &standby {
                    Some(standby) => standby.requests(&self.unit, requests),
                    None => requests,
                };
                let messages = match (&standby, self.filters.is_empty()) {
                    (_, true) => futures::stream::pending().boxed(),
                    // Opened on the runner's pull, which `former` and the timing cover too.
                    (Some(standby), false) => {
                        let (hub, unit) = (self.hub.clone(), self.unit.clone());
                        let (filters, start) = (self.filters.clone(), self.start_back.clone());
                        standby.messages(async move {
                            hub.consume_with_start(&unit, &filters, start.as_ref())
                                .await
                        })
                    }
                    (None, false) => {
                        let opened = self.hub.consume_with_start(
                            &self.unit,
                            &self.filters,
                            self.start_back.as_ref(),
                        );
                        former.of(opened).await?
                    }
                };
                Ok::<_, HubError>((requests, messages))
            })
            .await?;
        let boot_id = self.boot_id.clone();
        let boot_id = boot_id.or_else(|| self.boot.is_none().then(way::boot_id)?);
        let boot = self
            .boot
            .or_else(way::boot)
            .ok_or_else(|| HubError::Invalid("cannot read when this host last started".into()))?;
        let up = Up {
            running_version: self.version.clone(),
            boot: utc_stamp(boot),
            boot_id,
            host: self.host.clone(),
            running_commit: BUILD_COMMIT.map(str::to_owned),
            started_at: self
                .started
                .map_or_else(|| started_at().to_owned(), utc_stamp),
            id: new_id(),
            pid: std::process::id(),
        };
        let body = serde_json::to_value(&up).expect("up is JSON");
        self.hub
            .publish(Draft::new(format!("evt.{}.up", self.unit), body))
            .await?;
        tracing::info!(unit = %self.unit, version = %self.version, "up");
        let (status, rx) = watch::channel(Status::default());
        let (stop, stopped) = oneshot::channel::<()>();
        let (cut, cut_short) = oneshot::channel::<()>();
        let filters = self.filters.clone();
        let gate = Arc::new(Quiesce::default());
        let trouble = alive::Trouble::default();
        let hub = self.hub.clone();
        let clock = hub.clock();
        let now = clock.now();
        let file = self.host_file.clone();
        let stop_for = stopping::StopFor::new(file.clone(), timing.clone());
        let bucket = bucket::Bucket::new(&self.unit, hub.clone(), file.clone(), status.clone());
        let retry = self.retry.unwrap_or(waits.retry);
        let history = self.history.max(1);
        let lanes = lanes::Lanes::new(
            hub.clone(),
            self.unit.clone(),
            file.clone(),
            retry,
            history,
            status.clone(),
            self.lanes_at_once,
            self.lane_warn,
        );
        let ready = self
            .notify
            .map(|to| ready::Ready::with_timing(to, file, now, timing.clone()));
        let not_ready = ready.as_ref().map(|r| r.trouble.clone());
        let beats = alive::start(
            &self.unit,
            &up,
            hub.clone(),
            self.host_file,
            trouble.clone(),
            timing.clone(),
        );
        let host = up.host.clone();
        let unit = Arc::new(unit);
        let telling = ready.map(|ready| Telling {
            ctx: ctx.clone(),
            unit: unit.clone(),
            status: rx.clone(),
            gate: gate.clone(),
            alive: trouble.clone(),
            ready,
        });
        let runner = Runner {
            ctx,
            unit,
            up,
            ways: self.ways,
            read_only: self.read_only,
            addressed_only: self.addressed_only,
            overrides: self.overrides,
            retry,
            history,
            stuck: None,
            lanes: Some(lanes),
            status,
            gate: gate.clone(),
            alive: trouble,
            not_ready,
            former: former.clone(),
            stop_for: stop_for.clone(),
            timing: timing.clone(),
            standby,
            open_files,
            bucket: Arc::new(std::sync::Mutex::new(bucket)),
        };
        let task = tokio::spawn(settings::SERVICE_TIMING.scope(timing.clone(), async move {
            #[cfg(windows)]
            let _windows_timing = timing.for_windows_jobs();
            let mut rules = tokio::task::JoinSet::new();
            if let Some(host) = host {
                rules.spawn(async move { timing.follow(hub.as_ref(), &host).await });
            }
            // A dropped sender is no stop.
            let sent = async |by: oneshot::Receiver<()>| {
                if by.await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            // The runner holds several envelopes across awaits. Box it once per service.
            let work = Box::pin(async move {
                let mut telling = telling;
                // First, and before any message.
                if let Some(t) = &mut telling
                    && t.tell().await
                {
                    telling = None;
                }
                let telling = async {
                    if let Some(t) = telling {
                        t.until_told().await;
                    }
                    std::future::pending::<()>().await;
                };
                // Beside the work, one piece of which may take the unit hours: the service
                // manager ends a start that is not ready in time.
                tokio::select! {
                    biased;
                    () = telling => unreachable!("pending once it is told"),
                    ended = runner.run(requests, messages) => ended,
                }
            });
            let returns = Returns::new();
            let work = async {
                tokio::select! {
                    biased;
                    // Dropped where it is, the running unit's message with it.
                    () = sent(cut_short) => None,
                    ended = until_stopped(&gate, work, sent(stopped)) => ended,
                }
            };
            // A standby opens its consumer on a pull of the runner.
            let ended = returns.of(former.of(work)).await;
            // The readers are dropped, and the process may end once this task has. Each
            // return bounds its own waits.
            returns.done().await;
            let ended = ended.unwrap_or(Ok(()));
            if let Some(beats) = beats {
                beats.end().await;
            }
            ended
        }));
        Ok(Running {
            filters,
            status: rx,
            stop: Some(stop),
            cut: Some(cut),
            clock,
            stop_for,
            task,
        })
    }
}

/// A service that runs.
pub struct Running {
    filters: Vec<String>,
    status: watch::Receiver<Status>,
    stop: Option<oneshot::Sender<()>>,
    /// Ends the running unit of work too.
    cut: Option<oneshot::Sender<()>>,
    clock: Arc<dyn Clock>,
    stop_for: stopping::StopFor,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl Running {
    #[cfg(test)]
    pub(crate) fn stop_seconds(&self) -> u64 {
        self.stop_for.now().0
    }

    /// The subjects the service consumes.
    pub fn filters(&self) -> &[String] {
        &self.filters
    }

    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    /// Wait until `done` holds of the status.
    pub async fn wait(&mut self, done: impl Fn(&Status) -> bool) -> Status {
        self.status
            .wait_for(|s| done(s))
            .await
            .map(|s| s.clone())
            .unwrap_or_else(|_| self.status.borrow().clone())
    }

    /// Stop between units of work: the running one finishes, no other starts. Once it has
    /// stopped, the hub has back what its readers were given and did not read.
    pub async fn stop(mut self) -> Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.ended().await
    }

    /// Stop as [`stop`](Self::stop) does; but where `end` comes first, as where the
    /// running unit of work waits on what never comes, end it there. `None`: so ended.
    pub async fn stop_unless(mut self, end: impl Future<Output = ()>) -> Option<Result<()>> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        tokio::select! {
            biased;
            ended = self.ended() => Some(ended),
            () = end => {
                self.abort().await;
                None
            }
        }
    }

    /// Stop as [`stop`](Self::stop) does, but the running unit of work has only
    /// `[kit] stop_for` to finish: then it is ended where it is, and the hub has its message
    /// back at once. For a program that listens for SIGTERM itself (hgl-ai#5062).
    pub async fn stop_in_time(self) -> Result<()> {
        self.stop_in_time_on(std::future::ready(())).await
    }

    /// Stop as [`stop_in_time`](Self::stop_in_time) does; but where `end` comes first, as
    /// where a lease is lost, end the service there: the running unit of work, or the wait
    /// for what goes back to the hub. `None`: so ended. For a program that has to keep
    /// something while it stops (hgl-ai#7449).
    pub async fn stop_in_time_unless(
        mut self,
        end: impl Future<Output = ()>,
    ) -> Option<Result<()>> {
        tokio::select! {
            biased;
            ended = self.drain(std::future::ready(())) => Some(ended),
            () = end => {
                self.abort().await;
                None
            }
        }
    }

    /// Stop now as [`stop`](Self::stop) does, with no limit until `signal` arrives.
    /// From that signal the running work has `[kit] stop_for` to finish. A program
    /// replacing its binary can keep listening for SIGTERM during the stop.
    pub async fn stop_in_time_on(mut self, signal: impl Future<Output = ()>) -> Result<()> {
        self.drain(signal).await
    }

    /// The stop of [`stop_in_time_on`](Self::stop_in_time_on). Dropped, it cuts nothing.
    async fn drain(&mut self, signal: impl Future<Output = ()>) -> Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let mut cut = self.cut.take().expect("one stop");
        tokio::select! {
            biased;
            () = cut.closed() => return self.ended().await,
            () = signal => {}
        }
        let asked = self.clock.now();
        let (secs, refused) = self.stop_for.now();
        if let Some(why) = refused {
            tracing::warn!(%why, "stopping");
        }
        tracing::info!("asked to stop: [kit] stop_for gives the running work {secs}s");
        let end = asked + std::time::Duration::from_secs(secs);
        // The runner drops the receiver before it waits for readers and heartbeats.
        tokio::select! {
            biased;
            () = cut.closed() => {}
            () = self.clock.until(end) => {
                if cut.send(()).is_ok() {
                    tracing::warn!("the running work is not done in {secs}s: its message is given back");
                }
            }
        }
        self.ended().await
    }

    /// Run until the service ends: a hub error, the hub's streams closing, or SIGTERM. At
    /// SIGTERM it stops as [`stop_in_time`](Self::stop_in_time) does (hgl-ai#4869).
    ///
    /// A program with a way of its own to stop calls [`stop`](Self::stop),
    /// [`stop_in_time`](Self::stop_in_time), [`stop_unless`](Self::stop_unless) or
    /// [`stop_in_time_unless`](Self::stop_in_time_unless). It may call this once the service
    /// has ended ([`wait`](Self::wait)): the signal then stays as the program has it.
    pub async fn join(self) -> Result<()> {
        self.join_or(asked()).await
    }

    async fn join_or(mut self, asked: impl Future<Output = ()>) -> Result<()> {
        // The runner is gone: nothing is left to stop.
        if self.status.has_changed().is_err() {
            return self.ended().await;
        }
        tokio::select! {
            biased;
            ended = self.ended() => return ended,
            () = asked => {}
        }
        self.stop_in_time().await
    }

    /// End the service where it is. Once this returns, its task is gone.
    async fn abort(&mut self) {
        self.task.abort();
        drop((&mut self.task).await);
    }

    async fn ended(&mut self) -> Result<()> {
        (&mut self.task)
            .await
            .unwrap_or_else(|e| Err(HubError::Invalid(format!("the service stopped: {e}"))))
    }
}

struct Stuck {
    delivery: Arc<Delivery>,
    message: Message,
    why: String,
    /// When it is tried again, on the hub's clock.
    again: crate::Time,
    /// When its delivery is extended next, where that is before.
    beat: crate::Time,
}

/// Where the delivery of a message that the unit could not get past stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Hold {
    /// The unit cannot get past it: a `skip` may set it aside.
    Stuck,
    /// An instance hands it to the unit again: no `skip` takes it meanwhile.
    Trying,
    /// The unit got past it: acknowledged, or acknowledged where it comes again.
    Past,
    /// A `skip` set it aside: the instance that has the delivery settles it.
    Aside,
    /// Set aside and terminated: where it comes again, terminated again.
    Termed,
}

/// `doc.<unit>.stuck.<id>`: a message that the unit could not get past, whole at its
/// place, and where its delivery stands. Each step is put-if-revision, so a try of the
/// message and a `skip` never both take it: past is written before the delivery is
/// acknowledged, and termed after it is terminated. The kit's own document.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Held {
    message: Value,
    place: Place,
    /// When the hub took the message, which its place does not write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accepted_at: Option<crate::Time>,
    why: String,
    hold: Hold,
    /// The hub identity whose delivery it is, under the unit's durable name: only that
    /// consumer's settlement moves it on. Another consumer's delivery of the message,
    /// as of a unit on each host, is its own.
    consumer: String,
    /// The `skip` that set it aside.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skip: Option<String>,
    /// Renewed by the kit while it is handing the event back to the unit.
    /// Older holds and retries owned by a unit's own queue lack this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_until: Option<crate::Time>,
}

/// The consumer and place that must have settled before maintenance can trim this key.
pub(crate) fn past_delivery(id: &str, bytes: &[u8]) -> Option<(String, Place)> {
    let held: Held = serde_json::from_slice(bytes).ok()?;
    (held.hold == Hold::Past
        && held.message.pointer("/env/id")?.as_str()? == id
        && held.place.seq != 0
        && crate::hub::is_sender(&held.consumer))
    .then_some((held.consumer, held.place))
}

/// How the unit has a delivery, by its stuck document as [`Runner::begin`] read it.
#[derive(Debug, Clone, Copy)]
enum Had {
    /// Taken to try, at this revision of the document.
    Taken(Revision),
    /// Not held here: the document's revision as it was read, where there was one. A
    /// first mark writes over that revision only, so that a hold written meanwhile, as
    /// by another delivery of the message to this consumer, stays.
    Read(Option<Revision>),
}

/// What a delivery comes to, by where its message stands.
enum Begin {
    /// The unit has it.
    Hand(Had),
    Retry(Revision, Held),
    Ack(Revision),
    /// Terminated; then, at the revision where it is still aside, termed.
    Term(Option<(Revision, Held)>),
}

/// Where a run of a way comes to; a unit's own is `Out` or `Later`.
enum Way {
    Out(WayOutcome),
    /// Refused on what the run read: written to the claim first.
    Refuse(String),
    /// Not yet: asked again.
    Later,
    /// The claim moved on since the run read it: the run starts over from it.
    Again,
}

/// The claim as a run read it, and its revision then.
struct At {
    name: String,
    claim: Claim,
    revision: Revision,
}

impl Route {
    /// Keep at most this many later original records per request id so the route document
    /// stays bounded.
    const MAX_ORIGINS: usize = 64;

    fn to(self) -> To {
        match self.refused {
            Some(refused) => To::Refused(refused.why),
            None if self.passed => To::Host {
                host: self.host,
                moves: self.moves,
                held: !self.taken,
            },
            None => To::Here,
        }
    }

    /// Record when the hub took an original other than [`Self::from`] before passing it
    /// on this choice. Returns whether the route changed.
    fn record_origin(&mut self, m: &Message) -> bool {
        let Some(at) = m.accepted_at() else {
            return false;
        };
        if self.from.as_ref() == Some(&m.place) {
            return false;
        }
        if self.origins.get(&m.place.seq) == Some(&at) {
            return false;
        }
        if self.origins.len() >= Self::MAX_ORIGINS
            && self
                .origins
                .first_key_value()
                .is_some_and(|(&oldest, _)| m.place.seq < oldest)
        {
            return false;
        }
        self.origins.insert(m.place.seq, at);
        while self.origins.len() > Self::MAX_ORIGINS {
            self.origins.pop_first();
        }
        true
    }

    /// When the hub took the original record at `origin` (`Message::env.origin`), if this
    /// route recorded it.
    fn accepted_at_for(&self, origin: Option<u64>) -> Option<crate::Time> {
        let seq = origin?;
        if self.from.as_ref().is_some_and(|from| from.seq == seq) {
            return self.accepted_at;
        }
        self.origins.get(&seq).copied()
    }
}

struct Runner<U> {
    ctx: Ctx,
    unit: Arc<U>,
    up: Up,
    ways: Vec<String>,
    read_only: Vec<String>,
    addressed_only: bool,
    overrides: Vec<u32>,
    retry: chrono::Duration,
    history: usize,
    stuck: Option<Stuck>,
    lanes: Option<lanes::Lanes>,
    status: watch::Sender<Status>,
    gate: Arc<Quiesce>,
    alive: alive::Trouble,
    /// Why the service manager is not told yet that the unit is ready.
    not_ready: Option<ready::Trouble>,
    /// What a former process of the unit still holds.
    former: Former,
    stop_for: stopping::StopFor,
    timing: settings::Timing,
    /// It started as a standby.
    standby: Option<standby::Standby>,
    open_files: open_files::OpenFiles,
    /// A reader has it too and asks for none.
    bucket: Arc<std::sync::Mutex<bucket::Bucket>>,
}

/// The service manager is still to be told that the unit is ready.
struct Telling<U> {
    ctx: Ctx,
    unit: Arc<U>,
    status: watch::Receiver<Status>,
    gate: Arc<Quiesce>,
    alive: alive::Trouble,
    ready: ready::Ready,
}

impl<U: Unit> Telling<U> {
    /// One try: `true`, told.
    async fn tell(&mut self) -> bool {
        let _unit = self.gate.unit().await;
        let of_unit = self.unit.checks(&self.ctx).await;
        // Read once the unit has answered, with no wait from here to the notice: the work goes
        // on meanwhile, and may get stuck. By the status: a message that is tried again is
        // stuck until the unit got past it.
        let stuck = self.status.borrow().stuck.clone();
        let mut checks = vec![messages_check(&self.ctx.unit, stuck)];
        checks.extend(of_unit);
        checks.extend(self.alive.check());
        self.ready.tell(&checks, self.ctx.hub.clock().now())
    }

    async fn until_told(mut self) {
        let clock = self.ctx.hub.clock();
        loop {
            clock.until(self.ready.again).await;
            if self.tell().await {
                return;
            }
        }
    }
}

/// Whether the service of `unit` gets past its messages: `stuck`, the id of the one that it
/// does not, and why.
fn messages_check(unit: &str, stuck: Option<(String, String)>) -> Check {
    match stuck {
        None => Check::ok("messages", "none stuck"),
        Some((id, why)) => Check::fail(
            "messages",
            format!("cannot get past {id}: {why}"),
            format!("mend it, or set it aside: override {unit} skip"),
        ),
    }
}

/// `doc.<unit>.request-host.<kind>.<id>`: which host has a shared request. It stays, also
/// where the shared delivery comes again to another instance or the unit would choose
/// another host by now, but for one case: a host that is away and has not taken its copy.
/// Each change is put-if-revision, so a host that takes its copy and an instance that moves
/// the request never both do. The kit's own document.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Route {
    host: String,
    passed: bool,
    /// The host may have acted on it: no other one does. An earlier kit did not write it.
    #[serde(default = "taken")]
    taken: bool,
    /// How often another choice took the place of the last one.
    #[serde(default)]
    moves: u32,
    /// The original that the host was chosen for: a copy from before it is of an earlier
    /// record under the id. An earlier kit did not write it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<Place>,
    /// When the hub took that original, which its place does not write. An earlier kit did
    /// not write it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accepted_at: Option<crate::Time>,
    /// When the hub took other originals forwarded on this choice, by REQ sequence. Kept
    /// separate from `from` so an untaken copy of an earlier record is not dropped.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    origins: BTreeMap<u64, crate::Time>,
    /// No host has it: refused, as the one that it is for is away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused: Option<Unserved>,
}

fn taken() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Unserved {
    why: String,
    /// The record that it was decided for: a later one is decided anew.
    place: Place,
}

/// Where a shared request goes.
enum To {
    Here,
    /// Passed to this host. `held`: it has not taken its copy, so the original stays at the
    /// hub and is looked at again.
    Host {
        host: String,
        moves: u32,
        held: bool,
    },
    Refused(String),
}

/// `doc.<unit>.request-claim.<kind>.<id>`: what was first decided of a request of the
/// unit's own. The kit's own document.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Intake {
    /// Refused as late, and the unit never asked; else taken in time.
    late: bool,
    /// What its sender fixed ([`binding`]).
    bound: String,
    /// The record that it was decided for.
    place: Place,
}

/// `doc.<unit>.override-plan.<id>`: which values of a rewrite are in parts, agreed on by
/// all attempts before one writes a part. The kit's own document.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Plan {
    /// The attempt that has it: each one puts another, so that each take is a write.
    attempt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before: Option<InParts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after: Option<InParts>,
    /// Every part is written, and none is written again.
    written: bool,
}

/// The major version of the kit's own requests and events.
const V: u32 = 1;

// A slow read must not consume the capacity of another kind (hgl-ai#6280).
const READS_PER_KIND: usize = 16;

// Stop pulling requests when this many overflow returns await confirmation.
// Admitted work and the event stream continue to make progress.
const MAX_RETURNS: usize = 16;

enum Work {
    Request(Delivery),
    Message(Delivery),
    Retry,
    Beat,
}

impl<U: Unit> Runner<U> {
    fn lanes(&self) -> &lanes::Lanes {
        self.lanes.as_ref().expect("main runner has lanes")
    }

    fn lanes_mut(&mut self) -> &mut lanes::Lanes {
        self.lanes.as_mut().expect("main runner has lanes")
    }

    async fn run(mut self, mut requests: Deliveries, mut messages: Deliveries) -> Result<()> {
        let gate = self.gate.clone();
        let clock = self.ctx.hub.clock();
        let limits: std::collections::HashMap<_, _> = self
            .read_only
            .iter()
            .filter(|name| !matches!(name.as_str(), "health" | "override" | ""))
            .map(|name| {
                (
                    format!("req.{}.{name}", self.ctx.unit),
                    tokio::sync::Semaphore::new(READS_PER_KIND),
                )
            })
            .collect();
        let returns = tokio::sync::Semaphore::new(MAX_RETURNS);
        let mut saturated = std::collections::HashSet::new();
        let mut reads =
            futures::stream::FuturesUnordered::<futures::future::BoxFuture<'_, Result<()>>>::new();
        let mut steps: lanes::Steps<'_> = futures::stream::FuturesUnordered::new();
        let mut waits: lanes::Waits = futures::stream::FuturesUnordered::new();
        let mut pending_shared: Option<(Delivery, Message, crate::Time)> = None;
        let mut result = Ok(());
        if self.standby.is_none() && !self.addressed_only {
            self.lanes_mut().start(&mut waits).await?;
        }
        while result.is_ok() {
            // Only the wait for admission may be cancelled by a read failure. In
            // particular, keep polling reads and steps while stop prevents a new gate entry.
            let pull = returns.available_permits() > 0;
            let now = clock.now();
            let next_lane = if self.stuck.is_none() && steps.len() < self.lanes().at_once() {
                match &pending_shared {
                    None => self.lanes().next_ready(now, None),
                    Some((_, m, _)) if m.place.stream == hub::EVENTS => {
                        self.lanes().next_ready(now, Some(m.place.seq))
                    }
                    Some(_) => None,
                }
            } else {
                None
            };
            if pending_shared.is_some() && steps.is_empty() && next_lane.is_none() {
                let Some(guard) = (tokio::select! {
                    biased;
                    Some(done) = reads.next(), if !reads.is_empty() => {
                        result = done;
                        None
                    }
                    guard = gate.unit() => Some(guard),
                }) else {
                    continue;
                };
                let (d, m, _) = pending_shared.take().expect("pending shared");
                let _guard = guard;
                let mut done_waits = Vec::new();
                {
                    let run = Box::pin(self.handle(Arc::new(d), m));
                    tokio::pin!(run);
                    loop {
                        tokio::select! {
                            biased;
                            Some(done) = reads.next(), if !reads.is_empty() => result = result.and(done),
                            Some(done) = waits.next(), if !waits.is_empty() => done_waits.push(done),
                            done = &mut run => {
                                result = result.and(done);
                                break;
                            }
                        }
                    }
                }
                for done in done_waits {
                    result = result.and(self.lanes_mut().finish_wait(done, &mut waits).await);
                }
                continue;
            }
            if let Some(key) = next_lane {
                let Some(guard) = (tokio::select! {
                    biased;
                    Some(done) = reads.next(), if !reads.is_empty() => {
                        result = done;
                        None
                    }
                    Some(done) = steps.next(), if !steps.is_empty() => {
                        result = self.lanes_mut().finish_step(done, &mut waits).await;
                        None
                    }
                    guard = gate.unit() => Some(guard),
                }) else {
                    continue;
                };
                let unit = self.unit.clone();
                self.lanes_mut().start_step(&key, unit, guard, &mut steps);
                continue;
            }
            let lane_retry = (self.stuck.is_none() && pending_shared.is_none())
                .then(|| self.lanes().next_retry())
                .flatten();
            let shared_beat = pending_shared.as_ref().map(|(_, _, beat)| *beat);
            let standby_wait = self
                .standby
                .as_ref()
                .filter(|_| !self.addressed_only && !self.lanes().started());
            let pull_messages = self.stuck.is_none() && pending_shared.is_none();
            let (work, guard) = tokio::select! {
                biased;
                Some(done) = reads.next(), if !reads.is_empty() => {
                    result = done;
                    continue;
                }
                Some(done) = steps.next(), if !steps.is_empty() => {
                    result = self.lanes_mut().finish_step(done, &mut waits).await;
                    continue;
                }
                Some(done) = waits.next(), if !waits.is_empty() => {
                    result = self.lanes_mut().finish_wait(done, &mut waits).await;
                    continue;
                }
                () = async {
                    match standby_wait {
                        Some(s) => s.wait_open().await,
                        None => std::future::pending().await,
                    }
                }, if standby_wait.is_some() => {
                    result = self.lanes_mut().start(&mut waits).await;
                    continue;
                }
                () = async {
                    match lane_retry {
                        Some(at) => clock.until(at).await,
                        None => std::future::pending().await,
                    }
                }, if lane_retry.is_some() => {
                    result = self.lanes_mut().sweep_closed(&mut waits).await;
                    continue;
                }
                () = async {
                    match shared_beat {
                        Some(at) => clock.until(at).await,
                        None => std::future::pending().await,
                    }
                }, if shared_beat.is_some() => {
                    let (d, _, beat) = pending_shared.as_mut().expect("pending shared");
                    *beat = clock.now() + keep::BEAT;
                    if let Err(error) = d.in_progress().await {
                        tracing::warn!(%error, "could not keep a shared message");
                    }
                    continue;
                }
                next = async {
                    let work = self.next_work(&mut requests, &mut messages, pull, pull_messages).await;
                    (work, gate.unit().await)
                } => next,
            };
            let work = match work {
                Some(Ok(work)) => work,
                Some(Err(error)) => {
                    result = Err(error);
                    break;
                }
                None => break,
            };
            if let Work::Message(d) = work {
                let _guard = guard;
                match d.message.clone() {
                    Err(bad) => {
                        let mut done_steps = Vec::new();
                        let mut done_waits = Vec::new();
                        {
                            let run = Box::pin(self.bad_message(d, bad));
                            tokio::pin!(run);
                            loop {
                                tokio::select! {
                                    biased;
                                    Some(done) = reads.next(), if !reads.is_empty() => result = result.and(done),
                                    Some(done) = steps.next(), if !steps.is_empty() => done_steps.push(done),
                                    Some(done) = waits.next(), if !waits.is_empty() => done_waits.push(done),
                                    done = &mut run => {
                                        result = result.and(done);
                                        break;
                                    }
                                }
                            }
                        }
                        for done in done_steps {
                            result =
                                result.and(self.lanes_mut().finish_step(done, &mut waits).await);
                        }
                        for done in done_waits {
                            result =
                                result.and(self.lanes_mut().finish_wait(done, &mut waits).await);
                        }
                    }
                    Ok(m) => {
                        if !self.addressed_only && !self.lanes().started() {
                            result = self.lanes_mut().start(&mut waits).await;
                            if result.is_err() {
                                break;
                            }
                        }
                        let mut done_steps = Vec::new();
                        let mut done_waits = Vec::new();
                        let lane_key = {
                            let lookup = keep::kept(&*clock, &d, self.unit.lane(&self.ctx, &m));
                            tokio::pin!(lookup);
                            loop {
                                tokio::select! {
                                    biased;
                                    Some(done) = reads.next(), if !reads.is_empty() => result = result.and(done),
                                    Some(done) = steps.next(), if !steps.is_empty() => done_steps.push(done),
                                    Some(done) = waits.next(), if !waits.is_empty() => done_waits.push(done),
                                    found = &mut lookup => break found,
                                }
                            }
                        };
                        for done in done_steps {
                            result =
                                result.and(self.lanes_mut().finish_step(done, &mut waits).await);
                        }
                        for done in done_waits {
                            result =
                                result.and(self.lanes_mut().finish_wait(done, &mut waits).await);
                        }
                        if result.is_err() {
                            break;
                        }
                        match lane_key {
                            Err(error) => {
                                result = Err(error);
                                break;
                            }
                            Ok(Some(key)) => {
                                let mut done_steps = Vec::new();
                                {
                                    let intake = Box::pin(keep::kept(&*clock, &d, async {
                                        self.lanes_mut().take(&key, &m, &mut waits).await?;
                                        d.ack().await?;
                                        self.lanes_mut().after_ack(&key, &mut waits).await
                                    }));
                                    tokio::pin!(intake);
                                    loop {
                                        tokio::select! {
                                            biased;
                                            Some(done) = reads.next(), if !reads.is_empty() => result = result.and(done),
                                            Some(done) = steps.next(), if !steps.is_empty() => done_steps.push(done),
                                            done = &mut intake => {
                                                result = result.and(done);
                                                break;
                                            }
                                        }
                                    }
                                }
                                for done in done_steps {
                                    result = result
                                        .and(self.lanes_mut().finish_step(done, &mut waits).await);
                                }
                            }
                            Ok(None) => {
                                let now = clock.now();
                                let ahead = m.place.stream == hub::EVENTS
                                    && self.lanes().next_ready(now, Some(m.place.seq)).is_some();
                                if !steps.is_empty() || ahead {
                                    pending_shared = Some((d, m, now + keep::BEAT));
                                } else {
                                    let mut done_waits = Vec::new();
                                    {
                                        let run = Box::pin(self.handle(Arc::new(d), m));
                                        tokio::pin!(run);
                                        loop {
                                            tokio::select! {
                                                biased;
                                                Some(done) = reads.next(), if !reads.is_empty() => result = result.and(done),
                                                Some(done) = waits.next(), if !waits.is_empty() => done_waits.push(done),
                                                done = &mut run => {
                                                    result = result.and(done);
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    for done in done_waits {
                                        result = result.and(
                                            self.lanes_mut().finish_wait(done, &mut waits).await,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                continue;
            }
            let slots = match &work {
                Work::Request(d) => d
                    .message
                    .as_ref()
                    .ok()
                    .and_then(|m| limits.get(&m.env.kind)),
                _ => None,
            };
            let Some(slots) = slots else {
                // Never drop a claimed write mid-handler. Remember the first failure
                // and finish this unit (including settlement) before leaving the loop.
                let mut done_steps = Vec::new();
                {
                    let serial = Box::pin(self.serial(work, &mut waits));
                    tokio::pin!(serial);
                    loop {
                        tokio::select! {
                            biased;
                            Some(done) = reads.next(), if !reads.is_empty() => result = result.and(done),
                            Some(done) = steps.next(), if !steps.is_empty() => done_steps.push(done),
                            done = &mut serial => {
                                result = result.and(done);
                                break;
                            }
                        }
                    }
                }
                for done in done_steps {
                    result = result.and(self.lanes_mut().finish_step(done, &mut waits).await);
                }
                continue;
            };
            let Work::Request(mut d) = work else {
                unreachable!()
            };
            let msg = d.message.as_ref().expect("read request");
            let (permit, expired) = if let Ok(permit) = slots.try_acquire() {
                saturated.remove(&msg.env.kind);
                (permit, false)
            } else {
                // Only this loop takes permits, and it checked before pulling.
                let permit = returns.try_acquire().expect("room to return a read");
                if saturated.insert(msg.env.kind.clone()) {
                    tracing::warn!(unit = %self.ctx.unit, kind = %msg.env.kind, "all read slots occupied");
                }
                if msg
                    .env
                    .until
                    .is_some_and(|t| t <= self.ctx.hub.clock().now())
                {
                    // Use bounded return capacity for routing and a late answer only.
                    (permit, true)
                } else {
                    let id = msg.env.id.clone();
                    self.note(|s| s.deferred.push(id));
                    // An immediate return can put this same request first forever.
                    let delay = self
                        .retry
                        .to_std()
                        .unwrap_or_default()
                        .max(std::time::Duration::from_secs(1));
                    reads.push(Box::pin(async move {
                        let _unit = (guard, permit);
                        d.nak(delay).await
                    }));
                    continue;
                }
            };
            // A read has its own delivery identity and never handles a stuck event.
            let mut reader = Runner {
                ctx: self.ctx.clone(),
                unit: self.unit.clone(),
                up: self.up.clone(),
                ways: Vec::new(),
                read_only: self.read_only.clone(),
                addressed_only: self.addressed_only,
                overrides: Vec::new(),
                retry: self.retry,
                history: self.history,
                stuck: None,
                lanes: None,
                status: self.status.clone(),
                gate: gate.clone(),
                alive: self.alive.clone(),
                not_ready: self.not_ready.clone(),
                former: self.former.clone(),
                stop_for: self.stop_for.clone(),
                timing: self.timing.clone(),
                standby: self.standby.clone(),
                open_files: self.open_files.clone(),
                bucket: self.bucket.clone(),
            };
            if let Some(hub) = d.instance.take() {
                reader.ctx.hub = hub;
            }
            reads.push(Box::pin(async move {
                let _unit = (guard, permit);
                reader.request(d, expired, None).await
            }));
        }
        // Only a clean stream end drains reads and steps. On failure the active serial
        // unit has finished, so drop unsettled reads for redelivery. A sibling
        // may never finish and there need not be a stop signal to bound it.
        result?;
        while let Some(done) = steps.next().await {
            self.lanes_mut().finish_step(done, &mut waits).await?;
        }
        while let Some(done) = reads.next().await {
            done?;
        }
        Ok(())
    }

    async fn next_work(
        &self,
        requests: &mut Deliveries,
        messages: &mut Deliveries,
        pull: bool,
        pull_messages: bool,
    ) -> Option<Result<Work>> {
        let clock = self.ctx.hub.clock();
        let stuck = self.stuck.as_ref().map(|s| (s.again, s.beat));
        let held = async {
            let Some((again, beat)) = stuck else {
                return futures::future::pending().await;
            };
            clock.until(again.min(beat)).await;
            match clock.now() >= again {
                true => Work::Retry,
                false => Work::Beat,
            }
        };
        tokio::select! {
            r = requests.next(), if pull => r.map(|d| d.map(Work::Request)),
            m = messages.next(), if pull_messages => m.map(|d| d.map(Work::Message)),
            work = held => Some(Ok(work)),
        }
    }

    async fn serial(&mut self, work: Work, waits: &mut lanes::Waits) -> Result<()> {
        match work {
            Work::Request(mut d) => {
                let original = d
                    .instance
                    .take()
                    .map(|hub| std::mem::replace(&mut self.ctx.hub, hub));
                // A stuck message waits out the request, however long that runs.
                let held = self.stuck.as_ref().map(|s| s.delivery.clone());
                let clock = self.ctx.hub.clock();
                let request = self.request(d, false, Some(waits));
                let result = match &held {
                    Some(held) => keep::kept(&*clock, held, request).await,
                    None => request.await,
                };
                if let Some(hub) = original {
                    self.ctx.hub = hub;
                }
                result
            }
            Work::Message(_) => unreachable!("messages are handled in run"),
            Work::Beat => {
                let now = self.ctx.hub.clock().now();
                let stuck = self.stuck.as_mut().expect("stuck");
                stuck.beat = now + keep::BEAT;
                if let Err(error) = stuck.delivery.in_progress().await {
                    tracing::warn!(%error, "could not keep a stuck message");
                }
                Ok(())
            }
            Work::Retry => {
                let Stuck {
                    delivery, message, ..
                } = self.stuck.take().expect("stuck");
                self.handle(delivery, message).await
            }
        }
    }

    fn note(&self, f: impl FnOnce(&mut Status)) {
        let keep = self.history;
        self.status.send_modify(|s| {
            f(s);
            s.trim(keep);
        });
    }

    /// One run of the unit's handler for `m`. `until`: the end of its lease, where a retry or
    /// an `unskip` gives the message.
    fn run_of(&self, m: &Message, until: Option<crate::Time>) -> cost::Run {
        let hub = self.ctx.hub.clone();
        let fence = match until {
            Some(until) => Fence::new(hub, until),
            None => Fence::free(hub),
        };
        cost::Run::new(&self.ctx.unit, fence, m, self.status.clone(), self.history)
    }

    fn run_of_step(&self, cause: &Cause, until: Option<crate::Time>) -> cost::Run {
        let hub = self.ctx.hub.clone();
        let fence = match until {
            Some(until) => Fence::new(hub, until),
            None => Fence::free(hub),
        };
        cost::Run::new_step(
            &self.ctx.unit,
            fence,
            cause,
            self.status.clone(),
            self.history,
        )
    }

    async fn bad_message(&mut self, d: Delivery, bad: crate::Malformed) -> Result<()> {
        tracing::warn!(unit = %self.ctx.unit, subject = %bad.subject, why = %bad.reason,
            "a message the kit cannot read");
        let why = format!("its envelope: {}", bad.reason);
        self.note(|s| {
            s.handled
                .push((bad.place, String::new(), Handled::Refused(why)))
        });
        d.ack().await
    }

    /// One message, given or tried again. Where its stuck document is at its place, the
    /// delivery goes by it: one past is acknowledged, one set aside is terminated, and one
    /// stuck is taken to try, so that no `skip` takes it meanwhile.
    async fn handle(&mut self, d: Arc<Delivery>, m: Message) -> Result<()> {
        let clock = self.ctx.hub.clock();
        // From the first read of the hub through the settlement.
        let work = self.handle_kept(&d, &m);
        if let Some(why) = keep::kept(&*clock, &d, work).await? {
            let now = clock.now();
            self.stuck = Some(Stuck {
                delivery: d,
                message: m,
                why,
                again: now + self.retry,
                beat: now + keep::BEAT,
            });
        }
        Ok(())
    }

    /// Why the unit cannot get past the message, which is then held; `None`: it has its end
    /// here.
    async fn handle_kept(&mut self, d: &Delivery, m: &Message) -> Result<Option<String>> {
        let (at, handled) = match self.begin(m).await? {
            Begin::Hand(at) => {
                let run = self.run_of(m, None);
                (at, run.handle(&*self.unit, m).await)
            }
            Begin::Retry(revision, held) => match self.try_again(m, revision, held).await {
                Some(result) => result,
                None => return self.lost(d).await.map(|()| None),
            },
            settled => {
                let handled = match settled {
                    Begin::Term(aside) => {
                        d.term().await?;
                        // Termed once terminated, so a skip is done only once it is.
                        if let Some((r, held)) = aside {
                            let held = Held {
                                hold: Hold::Termed,
                                ..held
                            };
                            self.put_at(&self.held_name(&m.env.id), &held, r).await?;
                        }
                        Handled::Refused("set aside".into())
                    }
                    Begin::Ack(past) => {
                        d.ack().await?;
                        self.trim_past(m, past).await;
                        Handled::Done
                    }
                    Begin::Hand(_) | Begin::Retry(..) => unreachable!(),
                };
                self.note(|s| {
                    s.stuck = None;
                    s.handled.push((m.place.clone(), m.env.id.clone(), handled));
                });
                return Ok(None);
            }
        };
        if let Handled::Stuck(why) = &handled {
            let why = short_refusal(why);
            tracing::warn!(unit = %self.ctx.unit, id = %m.env.id, %why, "cannot get past a message");
            d.in_progress().await?;
            if self.mark(m, at, Hold::Stuck, &why).await?.is_none() {
                // Another instance took it, given again: it comes again, and is not held.
                return self.lost(d).await.map(|()| None);
            }
            let stuck = (m.env.id.clone(), why.clone());
            self.note(|s| s.stuck = Some(stuck));
            return Ok(Some(why));
        }
        if let Handled::Refused(why) = &handled {
            tracing::warn!(unit = %self.ctx.unit, id = %m.env.id, %why, "refused");
        }
        // Past before it is acknowledged: given again, it is acknowledged, not handed again.
        let mut past = None;
        if matches!(at, Had::Taken(_)) {
            past = self.mark(m, at, Hold::Past, "got past it").await?;
            if past.is_none() {
                let held = self.read_at::<Held>(&self.held_name(&m.env.id)).await?;
                let Some((h, revision)) = held else {
                    return self.lost(d).await.map(|()| None);
                };
                if h.place != m.place
                    || h.hold != Hold::Past
                    || h.consumer != self.ctx.hub.identity()
                {
                    return self.lost(d).await.map(|()| None);
                }
                past = Some(revision);
            }
        }
        d.ack().await?;
        if let Some(revision) = past {
            self.trim_past(m, revision).await;
        }
        self.note(|s| {
            s.stuck = None;
            s.handled.push((m.place.clone(), m.env.id.clone(), handled));
        });
        Ok(None)
    }

    // Only after confirmed settlement. Cleanup failure cannot undo the ack.
    async fn trim_past(&self, m: &Message, past: Revision) {
        let id = &m.env.id;
        let name = self.held_name(id);
        let hub = &self.ctx.hub;
        let trim = async {
            let created = hub.stream_state(&name).await?.created;
            // Even the acknowledged sequence could now belong to a different bucket.
            let Some(doc) = hub.doc_get_at(&name, past).await? else {
                return Ok(());
            };
            if serde_json::from_value::<Held>(doc.value).is_ok_and(|h| {
                h.hold == Hold::Past
                    && h.place == m.place
                    && h.consumer == hub.identity()
                    && h.message == m.to_json()
            }) {
                hub.doc_purge_before(&name, past, created).await?;
            }
            Ok::<_, HubError>(())
        };
        if let Err(error) = trim.await {
            tracing::warn!(%id, %past, %error, "could not purge old stuck revisions");
        }
    }

    /// A delivery whose stuck document another instance moved on: left to come again.
    async fn lost(&self, d: &Delivery) -> Result<()> {
        self.note(|s| s.stuck = None);
        d.nak(self.retry.to_std().unwrap_or_default()).await
    }

    fn held_name(&self, id: &str) -> String {
        format!("doc.{}.stuck.{id}", self.ctx.unit)
    }

    /// Where this delivery stands, by the stuck document at its place; one stuck is
    /// taken to try, and one set aside is terminated, then termed.
    async fn begin(&self, m: &Message) -> Result<Begin> {
        let (name, hub) = (self.held_name(&m.env.id), &self.ctx.hub);
        loop {
            let Some(doc) = hub.doc_get(&name).await? else {
                return Ok(Begin::Hand(Had::Read(None)));
            };
            let read = Begin::Hand(Had::Read(Some(doc.revision)));
            let held = match serde_json::from_value::<Held>(doc.value) {
                Ok(held) if held.place == m.place => held,
                _ => return Ok(read),
            };
            // Another consumer's: set aside, this delivery is terminated and the document
            // left to that consumer; else this one has the message to itself.
            if held.consumer != hub.identity() {
                return Ok(match held.hold {
                    Hold::Aside | Hold::Termed => Begin::Term(None),
                    Hold::Stuck | Hold::Trying | Hold::Past => read,
                });
            }
            match held.hold {
                Hold::Past => return Ok(Begin::Ack(doc.revision)),
                Hold::Termed => return Ok(Begin::Term(None)),
                Hold::Aside => return Ok(Begin::Term(Some((doc.revision, held)))),
                Hold::Stuck | Hold::Trying => {}
            }
            let trying = Held {
                hold: Hold::Trying,
                why: short_refusal(&held.why),
                retry_until: Some(hub.clock().now() + self.retry_window()),
                ..held
            };
            match hub.doc_update(&name, to_value(&trying), doc.revision).await {
                Ok(r) => return Ok(Begin::Retry(r, trying)),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn retry_window(&self) -> chrono::Duration {
        // Even a service set to retry immediately must not renew in a busy loop.
        (self.retry * 2).max(chrono::Duration::from_std(hub::nats::ACK_WAIT).expect("ack wait"))
    }

    /// Keep a long retry distinguishable from a crash even if the event ages out.
    /// Finish any renewal before marking the result at its new revision.
    async fn try_again(
        &self,
        m: &Message,
        mut revision: Revision,
        mut trying: Held,
    ) -> Option<(Had, Handled)> {
        let clock = self.ctx.hub.clock();
        let name = self.held_name(&m.env.id);
        let window = self.retry_window();
        let mut until = trying.retry_until.expect("kit retry");
        let run = self.run_of(m, Some(until));
        let work = run.handle(&*self.unit, m);
        tokio::pin!(work);
        loop {
            // The initial take or a renewal can itself arrive too late.
            if clock.now() >= until {
                return None;
            }
            run.resume();
            tokio::select! {
                biased;
                () = clock.until(until) => return None,
                done = &mut work => return (clock.now() < until).then_some((Had::Taken(revision), done)),
                () = clock.until(until - window / 2) => {}
            }
            // The handler does not run while the kit renews: that wait is none of its time.
            run.pause();
            let next = clock.now() + window;
            trying.retry_until = Some(next);
            tokio::select! {
                biased;
                () = clock.until(until) => return None,
                renewed = self.put_at(&name, &trying, revision) => match renewed {
                    Ok(Some(r)) if clock.now() < until => {
                        revision = r;
                        until = next;
                        run.fence.renew(until);
                    }
                    Ok(_) => return None,
                    Err(error) => {
                        tracing::warn!(%name, %error, "could not renew retry");
                        return None;
                    }
                }
            }
        }
    }

    /// Write where the message stands: at the revision that this instance took it at,
    /// or, first stuck, over a document of another place or that another consumer is
    /// past, at the revision that [`Self::begin`] read. A revision that moved on is
    /// another instance's or delivery's, which took the message given again or held it
    /// since, and one that another consumer holds is its own: `None`, this one leaves its
    /// delivery unsettled.
    async fn mark(&self, m: &Message, at: Had, hold: Hold, why: &str) -> Result<Option<Revision>> {
        let held = to_value(&Held {
            message: m.to_json(),
            place: m.place.clone(),
            accepted_at: m.accepted_at(),
            why: why.to_owned(),
            hold,
            consumer: self.ctx.hub.identity().to_owned(),
            skip: None,
            retry_until: None,
        });
        let (name, hub) = (self.held_name(&m.env.id), &self.ctx.hub);
        let theirs = |doc: &Doc| {
            serde_json::from_value::<Held>(doc.value.clone()).is_ok_and(|h| {
                h.place == m.place && h.consumer != hub.identity() && h.hold != Hold::Past
            })
        };
        let written = match (at, hub.doc_get(&name).await?) {
            (Had::Taken(r), _) => hub.doc_update(&name, held, r).await,
            (Had::Read(_), Some(doc)) if theirs(&doc) => return Ok(None),
            // A hold written since begin read the document: another delivery's.
            (Had::Read(seen), Some(doc)) if seen != Some(doc.revision) => return Ok(None),
            (Had::Read(_), Some(doc)) => hub.doc_update(&name, held, doc.revision).await,
            (Had::Read(_), None) => hub.doc_create(&name, held).await,
        };
        match written {
            Ok(r) => Ok(Some(r)),
            Err(HubError::Conflict { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Write `value` at `revision`; `None`, another wrote it first.
    async fn put_at<T: serde::Serialize>(
        &self,
        name: &str,
        value: &T,
        revision: Revision,
    ) -> Result<Option<Revision>> {
        match self
            .ctx
            .hub
            .doc_update(name, to_value(value), revision)
            .await
        {
            Ok(r) => Ok(Some(r)),
            Err(HubError::Conflict { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Claim before acting or forwarding. Even the chosen host may get the
    /// original again after a pass. Only its addressed copy may then answer.
    /// A read-only request has no claim. Within the duplicate window the hub stores
    /// one pass per original request record. A redelivered original may also be answered.
    ///
    /// A host that went down before it took its copy would leave the request unanswered,
    /// and to ask again under the id stores nothing new at the hub. So the original is
    /// looked at again until the copy is taken; where its host is away by then, the
    /// request goes to the host that the unit chooses now, or is refused.
    async fn route(&self, m: &Message, here: &str, read_only: bool) -> Result<To> {
        if read_only {
            let host = self.unit.request_host(&self.ctx, m).await?;
            return Ok(match host {
                Some(host) if host != here => To::Host {
                    host,
                    moves: 0,
                    held: false,
                },
                _ => To::Here,
            });
        }
        let key = self.route_name(m);
        loop {
            let Some((mut route, revision)) = self.read_at::<Route>(&key).await? else {
                let route = self.choose(m, here, 0).await?;
                match self.ctx.hub.doc_create(&key, to_value(&route)).await {
                    Ok(_) => return Ok(route.to()),
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e),
                }
            };
            let next = match &route.refused {
                Some(refused) if refused.place >= m.place => return Ok(route.to()),
                Some(_) => self.choose(m, here, route.moves + 1).await?,
                None if route.passed => match self.moved(m, here, &route).await? {
                    Some(mut next) => {
                        if next.refused.is_none() {
                            next.record_origin(m);
                        }
                        next
                    }
                    None if route.record_origin(m) => route,
                    None => return Ok(route.to()),
                },
                None if route.host == here => return Ok(To::Here),
                // A peer claimed this locally. Commit the switch to its addressed
                // copy before publishing, so a stop before ack cannot leave both
                // copies eligible to answer. A racing peer may have switched first.
                // It may have acted, so its copy counts as taken.
                None => {
                    route.passed = true;
                    route.record_origin(m);
                    route
                }
            };
            if self.put_at(&key, &next, revision).await?.is_some() {
                return Ok(next.to());
            }
        }
    }

    fn route_name(&self, m: &Message) -> String {
        format!(
            "doc.{}.request-host.{}.{}",
            self.ctx.unit, m.env.kind, m.env.id
        )
    }

    /// The host that the unit chooses now. One that acts here has it at once.
    async fn choose(&self, m: &Message, here: &str, moves: u32) -> Result<Route> {
        let selected = self.unit.request_host(&self.ctx, m).await?;
        let host = selected.unwrap_or_else(|| here.to_owned());
        Ok(Route {
            passed: host != here,
            taken: host == here,
            host,
            moves,
            from: Some(m.place.clone()),
            accepted_at: m.accepted_at(),
            origins: BTreeMap::new(),
            refused: None,
        })
    }

    /// What takes the place of the passed choice `route`: that its host has taken its copy;
    /// or, where that host is away and has not, another choice. `None`: it stays.
    async fn moved(&self, m: &Message, here: &str, route: &Route) -> Result<Option<Route>> {
        if route.taken || !is_host(&route.host) {
            return Ok(None);
        }
        // A host with an earlier kit does not write that it took its copy, but its claim.
        let taken = match self.read::<Intake>(&self.intake_name(m)).await {
            Ok(claim) => claim.is_some_and(|first| !first.late || first.place >= m.place),
            Err(HubError::Invalid(_)) => true,
            Err(e) => return Err(e),
        };
        if taken {
            return Ok(Some(Route {
                taken,
                ..route.clone()
            }));
        }
        if route.host == here {
            return Ok(None);
        }
        let Some(away) = self.away(&route.host).await? else {
            return Ok(None);
        };
        let refused = |why: String| {
            let place = m.place.clone();
            Ok(Some(Route {
                refused: Some(Unserved { why, place }),
                ..route.clone()
            }))
        };
        // No host would act on it by now.
        if m.env.until.is_some_and(|t| t <= self.ctx.hub.clock().now()) {
            return refused(format!("late: {away}"));
        }
        let next = self.choose(m, here, route.moves + 1).await?;
        if next.host == route.host {
            return refused(away);
        }
        if next.passed
            && is_host(&next.host)
            && let Some(too) = self.away(&next.host).await?
        {
            return refused(format!("{away}; {too}"));
        }
        tracing::warn!(unit = %self.ctx.unit, id = %m.env.id, to = %next.host, %away,
            "a request is moved");
        Ok(Some(next))
    }

    /// Why the unit's service on `host` takes no request: its sign of life (`alive.v1`)
    /// holds no longer. Both times are the hub's, that of the sign and that of this
    /// service's own last one, so no host's clock counts. `None`: it holds, or cannot be
    /// told, as where this service gives none under the host of its identity.
    async fn away(&self, host: &str) -> Result<Option<String>> {
        let Some(here) = self.up.host.as_deref() else {
            return Ok(None);
        };
        if self.ctx.hub.host() != Some(here) {
            return Ok(None);
        }
        let sign = async |host: &str| match Alive::name(&self.ctx.unit, host) {
            Ok(name) => self.ctx.hub.doc_get(&name).await,
            Err(why) => Err(HubError::Invalid(why)),
        };
        let Some(now) = sign(here).await?.map(|own| own.created) else {
            return Ok(None);
        };
        let away = |why: String| Ok(Some(format!("{} on {host} is away: {why}", self.ctx.unit)));
        let Some(last) = sign(host).await? else {
            return away("no sign of life".into());
        };
        match Alive::sign(&last.value, last.created, now) {
            Sign::Silent { since } => away(format!("last seen {}", utc_stamp(since))),
            // Unreadable: a document of the unit's own.
            Sign::Alive | Sign::Unreadable => Ok(None),
        }
    }

    /// Whether this host acts on its copy of a request passed to it: it says so before it
    /// does, at the revision that it read, and gets the choice as it stands then. `None`: the
    /// request was moved meanwhile, or the copy is of an earlier record under its id, which
    /// was refused before a later one was passed here.
    async fn take(&self, m: &Message, here: &str) -> Result<Option<Route>> {
        let key = self.route_name(m);
        loop {
            let found = self.read_at::<Route>(&key).await?;
            let own = Route {
                host: here.to_owned(),
                passed: true,
                taken: true,
                moves: found.as_ref().map_or(0, |(route, _)| route.moves),
                from: found.as_ref().and_then(|(route, _)| route.from.clone()),
                accepted_at: found.as_ref().and_then(|(route, _)| route.accepted_at),
                origins: found
                    .as_ref()
                    .map(|(route, _)| route.origins.clone())
                    .unwrap_or_default(),
                refused: None,
            };
            let written = match found {
                Some((route, _)) if route.host != here || route.refused.is_some() => {
                    return Ok(None);
                }
                Some((route, _)) if route.from.as_ref().is_some_and(|from| m.place <= *from) => {
                    return Ok(None);
                }
                Some((route, _)) if route.taken => return Ok(Some(route)),
                Some((_, revision)) => self.put_at(&key, &own, revision).await?.is_some(),
                None => match self.ctx.hub.doc_create(&key, to_value(&own)).await {
                    Ok(_) => true,
                    Err(HubError::Conflict { .. }) => false,
                    Err(e) => return Err(e),
                },
            };
            if written {
                return Ok(Some(own));
            }
        }
    }

    async fn request(
        &mut self,
        d: Delivery,
        expired: bool,
        lane_waits: Option<&mut lanes::Waits>,
    ) -> Result<()> {
        let clock = self.ctx.hub.clock();
        // From the first read of the hub through the settlement.
        keep::kept(&*clock, &d, self.request_kept(&d, expired, lane_waits)).await
    }

    async fn request_kept(
        &mut self,
        d: &Delivery,
        expired: bool,
        lane_waits: Option<&mut lanes::Waits>,
    ) -> Result<()> {
        let mut m = match d.message.clone() {
            Ok(m) => m,
            Err(bad) => {
                tracing::warn!(unit = %self.ctx.unit, subject = %bad.subject, why = %bad.reason,
                    "a request the kit cannot read");
                self.note(|s| {
                    s.unread.push(bad.place.clone());
                    s.settled.push(bad.place);
                });
                return d.ack().await;
            }
        };
        let id = m.env.id.clone();
        let own = format!("req.{}.", self.ctx.unit);
        let kind = m.env.kind.clone();
        let name = kind.strip_prefix(&own).unwrap_or_default();
        let kit = matches!(name, "override" | "health");
        let read_only = self.read_only.iter().any(|r| r == name);
        let here = self.ctx.hub.host();
        let valid = !name.is_empty()
            && d.subject == m.env.request_subject()
            && !matches!((here, m.env.host.as_deref()), (Some(h), Some(to)) if h != to)
            && !(kit && m.env.passed);
        let mut unrouted = None;
        if valid
            && !kit
            && m.env.host.is_none()
            && let Some(here) = here
        {
            match self.route(&m, here, read_only).await? {
                To::Here => {}
                To::Refused(why) => unrouted = Some(why),
                To::Host { host, .. } if !is_host(&host) => {
                    unrouted = Some("invalid request host".to_owned());
                }
                To::Host { host, moves, held } => {
                    let mut copy = m.clone();
                    copy.env.moves = moves;
                    let sent = self.ctx.hub.pass(&copy, &host).await?;
                    match held {
                        true => d.nak(self.retry.to_std().unwrap_or_default()).await?,
                        false => d.ack().await?,
                    }
                    // Once, however often a held one is looked at.
                    let passed = (m.place, sent.place);
                    self.note(|s| {
                        if !s.passed.contains(&passed) {
                            s.settled.push(passed.0.clone());
                            s.passed.push(passed);
                        }
                    });
                    return Ok(());
                }
            }
        }
        if valid
            && !read_only
            && m.env.passed
            && let Some(here) = here
        {
            let Some(route) = self.take(&m, here).await? else {
                tracing::info!(unit = %self.ctx.unit, %id, "a copy that is no longer this host's to act on");
                d.ack().await?;
                self.note(|s| s.settled.push(m.place));
                return Ok(());
            };
            if let Some(at) = route.accepted_at_for(m.env.origin) {
                m = m.with_original_accepted_at(at);
            }
        }
        // Its `until` is a whole second, as the envelope carries it and its sender waits
        // to it: late once the clock is there, where the sender's wait ends.
        let late = expired || m.env.until.is_some_and(|t| t <= self.ctx.hub.clock().now());
        // A standby asks its unit for nothing but its health (`checks` and `standby`).
        // Decided once, for what health says and for how it is answered: it may be opened
        // while the unit is asked.
        let waits = self.standby.clone().filter(|s| !s.is_open());
        // The kit's own by their exact subject and major version.
        // An override is read at each version the unit provides; health at the kit's own.
        let reads: &[u32] = match name {
            "override" => &self.overrides,
            _ => &[V],
        };
        let reply = match name {
            _ if !valid => Reply::refused(format!(
                "{} is not read on {}: a request comes on its kind",
                m.env.kind, d.subject
            )),
            _ if unrouted.is_some() => Reply::refused(unrouted.unwrap_or_default()),
            _ if kit && !reads.contains(&m.env.v) => Reply::refused(format!(
                "{} v{} is not read here: the kit reads {}",
                m.env.kind,
                m.env.v,
                reads
                    .iter()
                    .map(|v| format!("v{v}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            "override" => match self.override_(&m, late, lane_waits).await? {
                Some(reply) => reply,
                None => {
                    tracing::info!(unit = %self.ctx.unit, %id, "not yet: asked again");
                    self.note(|s| s.deferred.push(id));
                    let wait = self.retry.to_std().unwrap_or_default();
                    return d.nak(wait).await;
                }
            },
            "health" if late => Reply::refused(LATE),
            "health" => {
                let all = m.body["handled"] == true;
                let standby = self.unit.standby();
                let checks = self.checks(waits.as_ref(), all).await;
                Reply::value(self.up.health(&self.ctx.unit, &checks, standby))
            }
            // Asked again it changes nothing, so nothing is kept of it.
            _ if read_only && late => self
                .unit
                .late_request(&m)
                .unwrap_or_else(|| Reply::refused(LATE)),
            _ if read_only => self.unit.request(&self.ctx, &m).await,
            _ => match self.refusal(&m, late).await? {
                Some(why) => Reply::refused(why),
                None => self.unit.request(&self.ctx, &m).await,
            },
        }
        .with_reason();
        let mut answered = true;
        if m.env.reply.is_some() {
            let sent = match waits {
                Some(_) => {
                    let body = reply.body(&m.env.id);
                    self.ctx.hub.answer(&m, body).await.map(|()| true)
                }
                None => self.unit.answer_or_later(&self.ctx, &m, reply).await,
            };
            match sent {
                Ok(true) => {}
                Ok(false) => {
                    self.note(|s| s.deferred.push(id));
                    return d.nak(self.retry.to_std().unwrap_or_default()).await;
                }
                // One that the hub does not let this unit answer: settled, unanswered.
                Err(
                    e @ (HubError::Denied { .. } | HubError::Invalid(_) | HubError::NoRoute(_)),
                ) => {
                    tracing::warn!(unit = %self.ctx.unit, %id, error = %e, "cannot answer");
                    answered = false;
                }
                Err(e) => return Err(e),
            }
        }
        self.note(|s| {
            match answered {
                true => s.answered.push(id),
                false => s.unread.push(m.place.clone()),
            }
            s.settled.push(m.place.clone());
        });
        d.ack().await
    }

    fn intake_name(&self, m: &Message) -> String {
        format!(
            "doc.{}.request-claim.{}.{}",
            self.ctx.unit, m.env.kind, m.env.id
        )
    }

    /// Why the unit is not asked this request of its own; `None`, it is. Taken in time and
    /// refused as late are one conditional write, so of two deliveries of a request the
    /// first to write decides for both. One taken in time may have done the work and
    /// stopped before the hub had its answer, so the unit finishes it or repeats what it
    /// did, however late it comes again; another request under its id is refused. One
    /// refused as late was never asked of the unit: asked again, which is a later record,
    /// it is decided anew.
    async fn refusal(&self, m: &Message, late: bool) -> Result<Option<String>> {
        let name = self.intake_name(m);
        let own = Intake {
            late,
            bound: binding(m),
            place: m.place.clone(),
        };
        let decided = late.then(|| LATE.to_owned());
        loop {
            match self.ctx.hub.doc_create(&name, to_value(&own)).await {
                Ok(_) => return Ok(decided),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e),
            }
            let (first, revision) = match self.read_at::<Intake>(&name).await {
                Ok(Some(first)) => first,
                Ok(None) => continue,
                // The kit's own, which it cannot read: refused, and stops nothing.
                Err(HubError::Invalid(why)) => return Ok(Some(format!("cannot read {why}"))),
                Err(e) => return Err(e),
            };
            if !first.late {
                return Ok(match first.bound == own.bound {
                    true => None,
                    false if late => decided,
                    false => Some(format!("{} names another {}", m.env.id, m.env.kind)),
                });
            }
            // An earlier record's delivery, held until now, does not undo the refusal.
            if first.place >= own.place {
                return Ok(Some(LATE.to_owned()));
            }
            if self.put_at(&name, &own, revision).await?.is_some() {
                return Ok(decided);
            }
        }
    }

    /// `waits`: this service, where it is a standby that is not open yet. `all`: the row
    /// `handled` names every message kept.
    async fn checks(&mut self, waits: Option<&standby::Standby>, all: bool) -> Vec<Check> {
        let stuck = self.stuck.as_ref();
        let stuck = stuck.map(|s| (s.message.env.id.clone(), s.why.clone()));
        let messages = match (&stuck, self.former.until().await) {
            (None, Ok(Some(until))) => {
                let until = utc_stamp(whole_second_up(until));
                Check::warn(
                    "messages",
                    format!("waits for a message that the former process holds, until {until}"),
                    "none needed: the hub gives it again then",
                )
            }
            (None, Err(e)) => Check::warn(
                "messages",
                format!("cannot tell whether a former process still holds a message: {e}"),
                "ask again once the hub answers",
            ),
            _ => messages_check(&self.ctx.unit, stuck),
        };
        let mut checks = vec![messages];
        checks.extend(waits.iter().flat_map(|s| s.checks()));
        checks.extend(self.unit.checks(&self.ctx).await);
        checks.extend(self.alive.check());
        checks.extend(self.not_ready.as_ref().and_then(ready::Trouble::check));
        checks.extend(self.stop_for.check());
        if let Some(why) = self.timing.refusal() {
            checks.push(Check::warn("kit_rules", why, "mend the kit timing rules"));
        }
        checks.extend(self.open_files.check());
        let mut bucket = (self.bucket.lock()).unwrap_or_else(std::sync::PoisonError::into_inner);
        checks.push(bucket.check());
        drop(bucket);
        checks.extend(self.lanes.as_mut().and_then(lanes::Lanes::check));
        checks.push(cost::check(&self.status.borrow().worked, all));
        checks
    }

    fn record_name(&self, id: &str) -> String {
        format!("doc.{}.override.{id}", self.ctx.unit)
    }

    fn plan_name(&self, id: &str) -> String {
        format!("doc.{}.override-plan.{id}", self.ctx.unit)
    }

    fn claim_name(&self, id: &str) -> String {
        format!("doc.{}.override-claim.{id}", self.ctx.unit)
    }

    async fn read<T: serde::de::DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        Ok(self.read_at(name).await?.map(|(v, _)| v))
    }

    async fn read_at<T: serde::de::DeserializeOwned>(
        &self,
        name: &str,
    ) -> Result<Option<(T, Revision)>> {
        let Some(doc) = self.ctx.hub.doc_get(name).await? else {
            return Ok(None);
        };
        serde_json::from_value(doc.value)
            .map(|v| Some((v, doc.revision)))
            .map_err(|e| HubError::Invalid(format!("{name}: {e}")))
    }

    /// One override, decided once for its id. Its first write is the claim: a refusal,
    /// for one late or no override, which is spent; or the claim to act, before the way
    /// runs. The record follows, written once, also of a refusal, and the event is
    /// published from it, so the two never differ; then the claim says it is published.
    /// Asked again under its id, with the envelope and body that its sender fixed, it
    /// answers what was decided, and one cut short after its claim is finished, also
    /// when it comes late. A way that is run again for the id finds its own write:
    /// `skip` and `unskip` by the request that their documents name, a unit's way by
    /// `req.env.id` in its own write. Two runs of one `skip` or `unskip` are decided by
    /// the claim: each reads it before the item, and its first write to the item, or its
    /// refusal on what it read, goes through a put of the claim at that revision; one
    /// that finds the claim moved on starts over from it. `None`: not yet, as another
    /// instance or request has what it acts on, or as the unit's way says; it is asked
    /// again.
    async fn override_(
        &mut self,
        m: &Message,
        late: bool,
        mut waits: Option<&mut lanes::Waits>,
    ) -> Result<Option<Reply>> {
        // The envelope's id is checked as it is read: it is a key.
        let claim_name = self.claim_name(&m.env.id);
        let refused = |why: String| Ok(Some(Reply::refused(why)));
        loop {
            let mut claim: Option<(Claim, Revision)> = match self.read_at(&claim_name).await {
                Ok(c) => c,
                Err(e) => return unread(e),
            };
            let record = match self.read::<Record>(&self.record_name(&m.env.id)).await {
                Ok(r) => r,
                Err(e) => return unread(e),
            };
            // No claim, then a record: another run claimed and recorded it between the two
            // reads. The claim is read again, and its binding checked, before the record
            // is answered.
            if claim.is_none() && record.is_some() {
                claim = match self.read_at(&claim_name).await {
                    Ok(c) => c,
                    Err(e) => return unread(e),
                };
            }
            // One id names one override: asked again, it is the one claimed.
            if claim
                .as_ref()
                .is_some_and(|(c, _)| !same(&c.env, &m.env.fixed()) || !same(&c.body, &m.body))
            {
                return refused(format!("{} names another override", m.env.id));
            }
            if let Some(record) = record {
                // The kit writes the claim first: a record with none is not the kit's.
                if claim.is_none() {
                    return refused(format!("{} has a record that no claim names", m.env.id));
                }
                self.commit(&record).await?;
                return Ok(Some(answer_of(&record).repeated()));
            }
            let ov = serde_json::from_value::<Override>(m.body.clone())
                .map_err(|e| e.to_string())
                .and_then(|ov| ov.check().map(|()| ov))
                .map_err(|why| format!("not an override: {why}"));
            let again = claim.is_some();
            let (claim, revision) = match claim {
                Some(claim) => claim,
                None => {
                    let fresh = Claim {
                        request: m.env.id.clone(),
                        by: m.env.sender.clone(),
                        way: ov.as_ref().ok().map(|ov| short_way(&ov.way)),
                        env: m.env.fixed(),
                        body: m.body.clone(),
                        event: new_id(),
                        refusal: match &ov {
                            _ if late => Some(LATE.to_owned()),
                            Err(why) => Some(short_refusal(why)),
                            Ok(ov) => ov.over().map(|cut| cut.why()),
                        },
                        acts: false,
                        published: false,
                    };
                    match self.claim(&claim_name, &fresh).await? {
                        Some(revision) => (fresh, revision),
                        // Another instance claimed it as this one came.
                        None => return Ok(None),
                    }
                }
            };
            let ov = match ov {
                Ok(ov) => ov,
                Err(why) => {
                    let reply = Reply::refused(claim.refusal.clone().unwrap_or(why));
                    return Ok(Some(if again { reply.repeated() } else { reply }));
                }
            };
            let at = At {
                name: claim_name.clone(),
                claim: claim.clone(),
                revision,
            };
            // A claim that an earlier kit wrote may be over a bound, and not be refused.
            let over = ov.over().filter(|_| !claim.acts);
            let way = match (&claim.refusal, ov.way.as_str()) {
                // Refused before it acted, and spent: recorded as any override is.
                (Some(why), _) => Way::Out(WayOutcome::Refused(why.clone())),
                // It has not acted, as its claim says, so it is refused now. Of a unit's own
                // way the claim does not say it: that one runs, and finds its work if it did
                // any, so that no record says refused of what was done.
                (None, SKIP | UNSKIP) if let Some(over) = over => Way::Refuse(over.why()),
                (None, SKIP) => self.skip(&ov, &m.env.id, &at, waits.as_deref_mut()).await?,
                (None, UNSKIP) => {
                    self.unskip(&ov, &m.env.id, &at, waits.as_deref_mut())
                        .await?
                }
                (None, w) if self.ways.iter().any(|own| own == w) => {
                    let outcome = self.unit.way_or_later(&self.ctx, m, &ov).await;
                    outcome.map_or(Way::Later, Way::Out)
                }
                (None, w) => Way::Out(WayOutcome::Refused(format!(
                    "{w} is not a way of {}",
                    self.ctx.unit
                ))),
            };
            let event = claim.event.clone();
            let outcome = match way {
                Way::Out(outcome) => outcome,
                Way::Later => return Ok(None),
                Way::Again => continue,
                // The claim decides it: a run that acted meanwhile has moved it on.
                Way::Refuse(why) => {
                    let refusing = Claim {
                        refusal: Some(short_refusal(&why)),
                        ..claim
                    };
                    match self.put_at(&claim_name, &refusing, revision).await? {
                        Some(_) => WayOutcome::Refused(why),
                        None => continue,
                    }
                }
            };
            return self.record(m, ov, outcome, &event).await;
        }
    }

    /// Write the record of an override once, commit it, and answer it. A value that it has
    /// no room for is in parts, written before it. `None`: another attempt has them in hand,
    /// so it is asked again.
    async fn record(
        &self,
        m: &Message,
        ov: Override,
        outcome: WayOutcome,
        event: &str,
    ) -> Result<Option<Reply>> {
        let over = ov.over();
        let (outcome, refusal, mut changed) = match outcome {
            WayOutcome::Done(changed) => match changed.check() {
                Ok(()) => (Outcome::Done, None, changed),
                Err(why) => {
                    let why = format!("{} did its work, but its record breaks it: {why}", ov.way);
                    (Outcome::Refused, Some(why), Changed::default())
                }
            },
            WayOutcome::Refused(why) if why.is_empty() => {
                (Outcome::Refused, Some(NO_REASON.into()), Changed::default())
            }
            WayOutcome::Refused(why) => (Outcome::Refused, Some(why), Changed::default()),
        };
        changed.bound();
        let mut record = Record {
            request: m.env.id.clone(),
            by: m.env.sender.clone(),
            way: ov.way,
            item: ov.item,
            reason: ov.reason,
            thread: ov.thread,
            outcome,
            refusal,
            changed,
        };
        if record.outcome == Outcome::Refused {
            record.bound(over.clone());
        }
        let name = self.record_name(&m.env.id);
        let mut theirs = None;
        if !self.fits(&record, event) {
            let plan = match self.read_at(&self.plan_name(&record.request)).await {
                Ok(plan) => plan,
                Err(e) => return unread(e),
            };
            if !self.keep_in_parts(&mut record, event, plan).await? {
                theirs = self.read(&name).await?;
                if theirs.is_none() {
                    return Ok(None);
                }
            }
        }
        // Only of a claim that an earlier kit wrote, or of a way that gave other values
        // when it was run again.
        if theirs.is_none() && !self.fits(&record, event) {
            let way = &record.way;
            let why = format!("{way} did its work, but an event has no room for its record");
            (record.outcome, record.refusal) = (Outcome::Refused, Some(why));
            record.changed = Changed::default();
            record.bound(over);
        }
        if theirs.is_none() {
            match self.ctx.hub.doc_create(&name, to_value(&record)).await {
                Ok(_) => {}
                // Another instance recorded it first: answer what it did.
                Err(HubError::Conflict { .. }) => theirs = self.read(&name).await?,
                Err(e) => return Err(e),
            }
        }
        let repeated = theirs.is_some();
        let record = theirs.unwrap_or(record);
        self.commit(&record).await?;
        tracing::info!(unit = %self.ctx.unit, request = %record.request, way = %record.way,
            outcome = ?record.outcome, "override");
        let reply = answer_of(&record);
        Ok(Some(if repeated { reply.repeated() } else { reply }))
    }

    /// `evt.<unit>.override` of `record`, under the id that its claim fixed.
    fn event(&self, record: &Record, id: &str) -> Draft {
        let kind = format!("evt.{}.override", self.ctx.unit);
        Draft::new(kind, to_value(record)).v(V).id(id)
    }

    /// Whether the event of `record` has room for it, whichever host's instance publishes
    /// it: by the longest sender that there is, so that all decide alike. The document has
    /// more ([`hub::nats::MAX_DOC_BYTES`]).
    fn fits(&self, record: &Record, event: &str) -> bool {
        let longest = "x".repeat(hub::MAX_SENDER);
        let clock = self.ctx.hub.clock();
        let (env, body) = self.event(record, event).stamp(&longest, clock.as_ref());
        let place = Place::new(hub::EVENTS, 0);
        Message { env, body, place }.encode().len() <= hub::nats::MAX_MESSAGE_BYTES
    }

    /// Move the values of `record` that it has no room for into parts, the larger one
    /// first, under one plan for all attempts. An attempt takes the plan by its revision,
    /// also from another, and writes a part only while it holds it, over what is there: a
    /// write that an attempt before it has under way then fails. Once the plan says
    /// `written`, no attempt writes a part, and each names the plan's. Values that a way
    /// gives otherwise the second time can so leave a part that no record names, and never
    /// change one that a record names. A record that has no room even so gets no part.
    /// `there` is the plan as it was read. `false`: another has the plan, or there is a
    /// record.
    async fn keep_in_parts(
        &self,
        record: &mut Record,
        event: &str,
        there: Option<(Plan, Revision)>,
    ) -> Result<bool> {
        // Before this attempt plans parts of its own, which nobody would write.
        if let Some((plan, _)) = &there
            && plan.written
        {
            for (side, whole) in [(Side::Before, &plan.before), (Side::After, &plan.after)] {
                if let Some(whole) = whole {
                    let (inline, in_parts) = record.changed.side(side);
                    (*inline, *in_parts) = (None, Some(Box::new(whole.clone())));
                }
            }
            return Ok(true);
        }
        let (own, parts) = self.plan(record, event);
        let fits = self.fits(record, event);
        let name = self.plan_name(&record.request);
        let at = match there {
            // Also where nothing fits: the attempt that has it then writes no more.
            Some((_, at)) => self.put_at(&name, &own, at).await?,
            None if !fits => return Ok(true),
            None => match self.ctx.hub.doc_create(&name, to_value(&own)).await {
                Ok(at) => Some(at),
                Err(HubError::Conflict { .. }) => None,
                Err(e) => return Err(e),
            },
        };
        let Some(at) = at else { return Ok(false) };
        let recorded = self.record_name(&record.request);
        if self.ctx.hub.doc_get(&recorded).await?.is_some() {
            return Ok(false);
        }
        if !fits {
            return Ok(true);
        }
        for part in &parts {
            if !self.put_part(&name, at, part).await? {
                return Ok(false);
            }
        }
        let written = Plan {
            written: true,
            ..own
        };
        Ok(self.put_at(&name, &written, at).await?.is_some())
    }

    /// `record` with the values that it has no room for named as parts, and those parts.
    fn plan(&self, record: &mut Record, event: &str) -> (Plan, Vec<Part>) {
        let text = |v: &Option<Value>| v.as_ref().map(Value::to_string).unwrap_or_default();
        let mut sides = [
            (Side::Before, text(&record.changed.before)),
            (Side::After, text(&record.changed.after)),
        ];
        if sides[1].1.len() > sides[0].1.len() {
            sides.reverse();
        }
        let mut all = Vec::new();
        for (side, text) in sides.iter().filter(|(_, text)| !text.is_empty()) {
            let (whole, parts) = Part::split(&record.request, *side, text);
            all.extend(parts);
            let (inline, in_parts) = record.changed.side(*side);
            (*inline, *in_parts) = (None, Some(Box::new(whole)));
            if self.fits(record, event) {
                break;
            }
        }
        let plan = Plan {
            attempt: new_id(),
            before: record.changed.before_parts.as_deref().cloned(),
            after: record.changed.after_parts.as_deref().cloned(),
            written: false,
        };
        (plan, all)
    }

    /// Write `part` under the plan `plan` that this attempt took at `at`. The part is read
    /// before the plan is, so that one written since by the plan's next holder makes this
    /// write fail. `false`: another attempt has the plan.
    async fn put_part(&self, plan: &str, at: Revision, part: &Part) -> Result<bool> {
        let hub = &self.ctx.hub;
        let name = Part::name(&self.ctx.unit, &part.request, part.side, part.part);
        loop {
            let there = hub.doc_get(&name).await?;
            if hub.doc_get(plan).await?.is_none_or(|p| p.revision != at) {
                return Ok(false);
            }
            let written = match there {
                Some(doc) => hub.doc_update(&name, to_value(part), doc.revision).await,
                None => hub.doc_create(&name, to_value(part)).await,
            };
            match written {
                Ok(_) => return Ok(true),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// After its record: `evt.<unit>.override` from it, under the id that the claim
    /// fixed, until the claim says it is published, on the claim as the document holds
    /// it now; then a refused `unskip` lets its aside go, so that the message stays aside
    /// for another.
    async fn commit(&self, record: &Record) -> Result<()> {
        let hub = &self.ctx.hub;
        let name = self.claim_name(&record.request);
        while let Some((claim, revision)) = self.read_at::<Claim>(&name).await?
            && !claim.published
        {
            hub.publish(self.event(record, &claim.event)).await?;
            let published = Claim {
                published: true,
                ..claim
            };
            if self.put_at(&name, &published, revision).await?.is_some() {
                break;
            }
        }
        if record.way != UNSKIP || record.outcome != Outcome::Refused {
            return Ok(());
        }
        let Some(id) = record.item.id.as_deref().filter(|id| is_id(id)) else {
            return Ok(());
        };
        let name = self.aside_name(id);
        let Some(doc) = hub.doc_get(&name).await? else {
            return Ok(());
        };
        if let Ok(mut aside) = serde_json::from_value::<Aside>(doc.value)
            && aside
                .unskip
                .as_ref()
                .is_some_and(|t| t.request == record.request && t.refused.is_some())
        {
            aside.unskip = None;
            self.put_at(&name, &aside, doc.revision).await?;
        }
        Ok(())
    }

    /// Write the claim: its revision; `None`, another instance wrote one first.
    async fn claim(&self, name: &str, claim: &Claim) -> Result<Option<Revision>> {
        match self.ctx.hub.doc_create(name, to_value(claim)).await {
            Ok(r) => Ok(Some(r)),
            Err(HubError::Conflict { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The claim says that the request acts, put at the revision that the run read
    /// before its first write to the item: `false`, another run moved it on since.
    async fn act(&self, at: &At) -> Result<bool> {
        let acts = Claim {
            acts: true,
            ..at.claim.clone()
        };
        Ok(self.put_at(&at.name, &acts, at.revision).await?.is_some())
    }

    fn aside_name(&self, id: &str) -> String {
        format!("doc.{}.aside.{id}", self.ctx.unit)
    }

    /// `skip`: set aside a message that the unit cannot get past. Its first write moves
    /// the stuck document from stuck to aside, by its revision, so that no try of the
    /// message runs meanwhile; then the aside document. The instance that has the
    /// delivery terminates it, then terms it; the skip is done once it is termed, or once
    /// the hub says the delivery is settled, where its settler stopped before it termed
    /// it, and until then asked again. Run again for one request, it finds its own
    /// writes and goes on from them.
    async fn write_aside(&self, id: &str, aside: &Aside) -> Result<bool> {
        let hub = &self.ctx.hub;
        let aside_name = self.aside_name(id);
        match hub.doc_get(&aside_name).await? {
            Some(doc) => match serde_json::from_value::<Aside>(doc.value.clone()) {
                Ok(a) if a.skip == aside.skip && a.place == aside.place => Ok(true),
                // Set aside before and given again: this is a second time.
                _ => Ok(self
                    .put_at(&aside_name, aside, doc.revision)
                    .await?
                    .is_some()),
            },
            None => match hub.doc_create(&aside_name, to_value(aside)).await {
                Ok(_) => Ok(true),
                Err(HubError::Conflict { .. }) => Ok(false),
                Err(e) => Err(e),
            },
        }
    }

    async fn skip(
        &mut self,
        ov: &Override,
        request: &str,
        at: &At,
        waits: Option<&mut lanes::Waits>,
    ) -> Result<Way> {
        let refused = |why: String| Ok(Way::Refuse(why));
        let Some(id) = ov.item.id.clone().filter(|id| !id.is_empty()) else {
            return refused("skip names the message by its id".into());
        };
        let msg_id = is_id(&id);
        let (name, hub) = (self.held_name(&id), self.ctx.hub.clone());
        let held = if msg_id {
            loop {
                let Some(doc) = hub.doc_get(&name).await? else {
                    break None;
                };
                let Ok(mut held) = serde_json::from_value::<Held>(doc.value) else {
                    break None;
                };
                match held.hold {
                    Hold::Aside | Hold::Termed if held.skip.as_deref() == Some(request) => {
                        break Some(held);
                    }
                    Hold::Aside | Hold::Termed => return refused(format!("{id} is set aside")),
                    Hold::Trying => {
                        let until = held
                            .retry_until
                            .unwrap_or_else(|| doc.created + self.retry_window());
                        if held.place.stream != hub::EVENTS
                            || held.message["env"]["id"] != id
                            || hub.clock().now() < until
                            || hub.read_at(&held.place).await?.is_some()
                            // A unit can take over a settled delivery in its own queue.
                            || (held.retry_until.is_none()
                                && hub.settled(&held.consumer, &self.ctx.unit, &held.place).await?)
                        {
                            return Ok(Way::Later);
                        }
                        // A concurrent renewal or completion invalidates this observation.
                        if hub
                            .doc_get(&name)
                            .await?
                            .is_none_or(|now| now.revision != doc.revision)
                        {
                            continue;
                        }
                        return refused(format!("{id}: interrupted retry, source event is gone"));
                    }
                    Hold::Past => break None,
                    Hold::Stuck => {
                        if !self.act(at).await? {
                            return Ok(Way::Again);
                        }
                        held.hold = Hold::Aside;
                        held.skip = Some(request.to_owned());
                        if self.put_at(&name, &held, doc.revision).await?.is_some() {
                            break Some(held);
                        }
                    }
                }
            }
        } else {
            None
        };
        let Some(held) = held else {
            return self.skip_lane(&id, msg_id, request, at, waits).await;
        };
        let aside = Aside {
            message: held.message.clone(),
            place: held.place.clone(),
            accepted_at: held.accepted_at,
            skip: Some(request.to_owned()),
            unskip: None,
            extra: Default::default(),
        };
        if !self.write_aside(&id, &aside).await? {
            return Ok(Way::Later);
        }
        // Held here: settled now, as a try of it would.
        if let Some(stuck) = self
            .stuck
            .take_if(|s| s.message.env.id == id && s.message.place == held.place)
            .filter(|_| held.consumer == hub.identity())
        {
            self.handle(stuck.delivery, stuck.message).await?;
        }
        let done = Way::Out(WayOutcome::Done(Changed {
            aside: Some(id),
            ..Changed::default()
        }));
        let Some(doc) = hub.doc_get(&name).await? else {
            return Ok(Way::Later);
        };
        let now = serde_json::from_value::<Held>(doc.value)
            .map_err(|e| HubError::Invalid(format!("{name}: {e}")))?;
        if now.place != held.place || now.skip != held.skip {
            return Ok(Way::Later);
        }
        match now.hold {
            Hold::Termed => Ok(done),
            // Terminated by the consumer whose delivery it is, which stopped before it
            // termed it.
            Hold::Aside
                if hub
                    .settled(&now.consumer, &self.ctx.unit, &now.place)
                    .await? =>
            {
                let termed = Held {
                    hold: Hold::Termed,
                    ..now
                };
                let written = self.put_at(&name, &termed, doc.revision).await?;
                Ok(if written.is_some() { done } else { Way::Later })
            }
            _ => Ok(Way::Later),
        }
    }

    async fn skip_lane(
        &mut self,
        id: &str,
        msg_id: bool,
        request: &str,
        at: &At,
        waits: Option<&mut lanes::Waits>,
    ) -> Result<Way> {
        let refused = |why: String| Ok(Way::Refuse(why));
        let target = match &self.lanes {
            Some(lanes) => lanes.find_held(id, msg_id).await?,
            None => lanes::SkipTarget::None,
        };
        match target {
            lanes::SkipTarget::Busy => Ok(Way::Later),
            lanes::SkipTarget::Doubt(key) => {
                refused(format!("{id}: lane {key} has an effect in doubt"))
            }
            lanes::SkipTarget::Message { key, msg } => {
                if !self.act(at).await? {
                    return Ok(Way::Again);
                }
                let aside = Aside {
                    message: msg.to_json(),
                    place: msg.place.clone(),
                    accepted_at: msg.accepted_at(),
                    skip: Some(request.to_owned()),
                    unskip: None,
                    extra: Default::default(),
                };
                if !self.write_aside(id, &aside).await? {
                    return Ok(Way::Later);
                }
                self.lanes_mut()
                    .skip_done(&key, Some(&msg), waits.expect("waits"))
                    .await?;
                Ok(Way::Out(WayOutcome::Done(Changed {
                    aside: Some(id.to_owned()),
                    ..Changed::default()
                })))
            }
            lanes::SkipTarget::Entry { key } => {
                if !self.act(at).await? {
                    return Ok(Way::Again);
                }
                self.lanes_mut()
                    .skip_done(&key, None, waits.expect("waits"))
                    .await?;
                Ok(Way::Out(WayOutcome::Done(Changed::default())))
            }
            lanes::SkipTarget::None => {
                if msg_id {
                    if at.claim.acts
                        && self.ctx.hub.doc_get(&self.held_name(id)).await?.is_none()
                        && let Some(aside) = self.read::<Aside>(&self.aside_name(id)).await?
                        && aside.skip.as_deref() == Some(request)
                    {
                        return Ok(Way::Out(WayOutcome::Done(Changed {
                            aside: Some(id.to_owned()),
                            ..Changed::default()
                        })));
                    }
                    refused(format!(
                        "{id} is not a message that {} cannot get past",
                        self.ctx.unit
                    ))
                } else {
                    refused("skip names the message by its id".into())
                }
            }
        }
    }

    /// The `skip` that set the message `id` aside is committed: its record, done and of
    /// this aside, is published, as its claim says. `Ok(false)`: its record is to come.
    /// `Err` of a reason: an aside that no done skip of the kit's set down, or one whose
    /// documents it cannot read.
    async fn committed(
        &self,
        id: &str,
        aside: &Aside,
    ) -> Result<std::result::Result<bool, String>> {
        let not_kit = || format!("{id} was not set aside by a skip that the kit recorded");
        let Some(skip) = aside.skip.as_deref().filter(|s| is_id(s)) else {
            return Ok(Err(not_kit()));
        };
        let unread = |e: HubError| match e {
            HubError::Invalid(why) => Ok(Err(format!("cannot read {why}"))),
            e => Err(e),
        };
        let claim = match self.read::<Claim>(&self.claim_name(skip)).await {
            Ok(c) => c,
            Err(e) => return unread(e),
        };
        let record = match self.read::<Record>(&self.record_name(skip)).await {
            Ok(r) => r,
            Err(e) => return unread(e),
        };
        let of_this = |r: &Record| {
            r.way == SKIP
                && r.outcome == Outcome::Done
                && r.item.id.as_deref() == Some(id)
                && r.changed.aside.as_deref() == Some(id)
        };
        Ok(match (claim, record) {
            (Some(c), _) if c.way.as_deref() != Some(SKIP) => Err(not_kit()),
            (Some(c), None) if !c.published => Ok(false),
            (Some(c), Some(r)) if of_this(&r) => Ok(c.published),
            _ => Err(not_kit()),
        })
    }

    /// `unskip`: give the unit a message set aside, once its `skip` is committed. The
    /// request takes the aside by revision before the unit has it, under a lease of the
    /// hub's clock, in whole seconds, that the attempt renews while the unit has the
    /// message. The attempt whose lease is taken over, or ends unrenewed, stops the unit's
    /// work and writes nothing more; another attempt takes the aside over a retry after
    /// the lease ends, so that no two handlers run together. The kit's own outcome is
    /// written by compare-and-set on the aside, under the attempt that holds it. The
    /// unit's effects are fenced at the call only (see [`Fence`]). A unit stopped mid-work
    /// is given it again by the attempt that takes over: it keeps a message idempotent by
    /// its id. How it ended is written to the aside before
    /// its record: given; or refused, which the record lets go. Asked again, it answers by
    /// what the aside says of it; one whose record is written answers that.
    async fn unskip(
        &mut self,
        ov: &Override,
        request: &str,
        at: &At,
        mut waits: Option<&mut lanes::Waits>,
    ) -> Result<Way> {
        let refused = |why: String| Ok(Way::Refuse(why));
        let Some(id) = ov.item.id.clone().filter(|id| is_id(id)) else {
            return refused("unskip names the message by its id".into());
        };
        let name = self.aside_name(&id);
        let Some(doc) = self.ctx.hub.doc_get(&name).await? else {
            return refused(format!("{id} is not set aside"));
        };
        let parsed = serde_json::from_value::<Aside>(doc.value.clone())
            .map_err(|e| e.to_string())
            .and_then(|a| a.message().map(|m| (a, m)));
        let (mut aside, message) = match parsed {
            Ok(both) => both,
            Err(e) => return refused(format!("{name}: {e}")),
        };
        // The skip is recorded of the message by its id: the aside holds that message.
        if message.env.id != id {
            return refused(format!("{name} holds {}, not {id}", message.env.id));
        }
        match self.committed(&id, &aside).await? {
            Ok(true) => {}
            Ok(false) => return Ok(Way::Later),
            Err(why) => return refused(why),
        }
        let lane_key = self.unit.lane(&self.ctx, &message).await?;
        if lane_key
            .as_deref()
            .is_some_and(|k| self.lanes.as_ref().is_some_and(|l| l.is_running(k)))
        {
            return Ok(Way::Later);
        }
        let done = WayOutcome::Done(Changed {
            aside: Some(id.clone()),
            ..Changed::default()
        });
        let now = self.ctx.hub.clock().now();
        let mut taken = match &aside.unskip {
            Some(t) if t.request == request => match &t.refused {
                _ if t.given => return Ok(Way::Out(done)),
                // The unit's refusal, under the attempt: not one on what this run read.
                Some(why) => return Ok(Way::Out(WayOutcome::Refused(why.clone()))),
                // Another attempt of this request runs it: asked again once its lease is
                // over by a retry, as that attempt stops its unit's work at the lease's end.
                None if t.until + self.retry > now => return Ok(Way::Later),
                None => t.clone(),
            },
            Some(t) if t.given => return refused(format!("{id} is not set aside")),
            // Another request has it, until it is given or let go.
            Some(_) => return Ok(Way::Later),
            None => {
                // Let go by this request's refusal, whose record is written first: asked
                // again, it answers that record.
                if self
                    .ctx
                    .hub
                    .doc_get(&self.record_name(request))
                    .await?
                    .is_some()
                {
                    return Ok(Way::Later);
                }
                Taken {
                    request: request.to_owned(),
                    attempt: String::new(),
                    until: now,
                    given: false,
                    refused: None,
                }
            }
        };
        taken.attempt = new_id();
        let lease = self.retry * 2;
        taken.until = whole_second_up(now + lease);
        aside.unskip = Some(taken.clone());
        if !self.act(at).await? {
            return Ok(Way::Again);
        }
        let Some(revision) = self.put_at(&name, &aside, doc.revision).await? else {
            return Ok(Way::Later);
        };
        let clock = self.ctx.hub.clock();
        // Its lease ended as the write came back: another attempt may have it.
        if clock.now() >= taken.until {
            return Ok(Way::Later);
        }
        let lane = match &lane_key {
            Some(key) => Some(
                self.lanes_mut()
                    .open_for_unskip(key, waits.as_deref_mut().expect("waits"))
                    .await?,
            ),
            None => None,
        };
        // The unit's effects go through a hub that refuses those that start once the lease
        // is over, also from work that outlives the handler. It is closed however this attempt
        // ends: also where it is dropped, as by a stop that ends the running work, so that no
        // effect starts once it is gone.
        let cause = lane.as_ref().map(|_| Cause::Message(message.clone()));
        let run = match &cause {
            Some(cause) => self.run_of_step(cause, Some(taken.until)),
            None => self.run_of(&message, Some(taken.until)),
        };
        let this = &*self;
        let keep = async {
            let (mut at, mut kept) = (revision, aside.clone());
            loop {
                let until = kept.unskip.as_ref().expect("taken").until;
                clock.until(until - this.retry).await;
                let next = whole_second_up(clock.now() + lease);
                kept.unskip.as_mut().expect("taken").until = next;
                tokio::select! {
                    biased;
                    // Not renewed by the end of its lease: the unit's work stops, a retry
                    // before another attempt may take the aside over.
                    () = clock.until(until) => return Ok(()),
                    renewed = this.put_at(&name, &kept, at) => match renewed {
                        Ok(Some(r)) if clock.now() < until => {
                            at = r;
                            run.fence.renew(next);
                        }
                        // Taken over, or come back too late: the unit's work stops here.
                        Ok(_) => return Ok(()),
                        Err(e) => return Err(e),
                    },
                }
            }
        };
        let work = async {
            match (&lane, &cause) {
                (Some(lane), Some(cause)) => run.step(&*this.unit, lane, cause).await,
                _ => run.handle(&*this.unit, &message).await,
            }
        };
        // The lease first: the handler is not polled once it is over.
        let expired = tokio::select! {
            biased;
            kept = keep => {
                run.fence.close();
                tracing::warn!(unit = %this.ctx.unit, %id, "unskip: its lease is over");
                Err(kept)
            }
            handled = work => Ok(handled),
        };
        drop(run);
        if let Some(key) = &lane_key {
            self.lanes_mut()
                .after_unskip(key, waits.expect("waits"))
                .await?;
        }
        let handled = match expired {
            Ok(handled) => handled,
            Err(kept) => return kept.map(|()| Way::Later),
        };
        let unit = &self.ctx.unit;
        match &handled {
            Handled::Done => taken.given = true,
            Handled::Stuck(why) => {
                let why = format!("{unit} still cannot get past it: {why}");
                taken.refused = Some(short_refusal(&why));
            }
            Handled::Refused(why) => {
                let why = format!("{unit} refuses it, so it stays aside: {why}");
                taken.refused = Some(short_refusal(&why));
            }
        }
        // At the revision of this attempt's last renewal; one that another attempt took
        // over has its outcome recorded instead.
        loop {
            let Some(doc) = self.ctx.hub.doc_get(&name).await? else {
                return Ok(Way::Later);
            };
            let Ok(mut now) = serde_json::from_value::<Aside>(doc.value) else {
                return Ok(Way::Later);
            };
            if now
                .unskip
                .as_ref()
                .is_none_or(|t| t.attempt != taken.attempt)
            {
                return Ok(Way::Later);
            }
            now.unskip = Some(taken.clone());
            if self.put_at(&name, &now, doc.revision).await?.is_some() {
                break;
            }
        }
        if let Some(why) = taken.refused {
            return Ok(Way::Out(WayOutcome::Refused(why)));
        }
        let (place, mid) = (message.place, message.env.id);
        self.note(|s| s.handled.push((place, mid, handled)));
        Ok(Way::Out(done))
    }
}

/// The hub that a unit has for one message. It counts the calls ([`Cost`]).
///
/// Given by retry or `unskip`, it is a fence too: the unit's effects (publish, note,
/// request, answer, write) are refused once the attempt's lease is over or the attempt
/// has ended, by its return or by being dropped; its reads go through. The open of a note
/// reader is an effect too: it sets or takes away the reader's inactivity limit.
///
/// The fence is checked when a call starts, not where the hub applies it: the hub's
/// compare-and-set covers one document, so a unit's write cannot be tied to the
/// aside's attempt. A call that starts inside the lease lands before another attempt
/// may take the aside over, unless the hub takes longer than a retry to apply it.
/// One slower than that, as one held at a stalled hub, may land after the takeover;
/// a unit keeps such work idempotent by the message's id, as it does for a handler
/// that was stopped.
struct Fence {
    hub: Arc<dyn Hub>,
    /// The end of the lease; `None`, it is over.
    until: std::sync::Mutex<Option<crate::Time>>,
    /// It has no lease and refuses nothing, also once the handler has returned.
    free: bool,
    /// The calls passed on, and the writes among them: under one lock, so that work beside
    /// the handler never shows a write that is no call yet.
    count: std::sync::Mutex<(u32, u32)>,
}

impl Fence {
    fn new(hub: Arc<dyn Hub>, until: crate::Time) -> Self {
        Self {
            hub,
            until: std::sync::Mutex::new(Some(until)),
            free: false,
            count: std::sync::Mutex::default(),
        }
    }

    fn free(hub: Arc<dyn Hub>) -> Self {
        Self {
            free: true,
            ..Self::new(hub, crate::Time::UNIX_EPOCH)
        }
    }

    /// The calls passed on so far, and the writes among them.
    fn counted(&self) -> (u32, u32) {
        *self.count.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn count(&self, more: u32) {
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        let (calls, writes) = *count;
        *count = (calls.saturating_add(1), writes.saturating_add(more));
    }

    /// The hub, for one call that writes nothing.
    fn call(&self) -> &dyn Hub {
        self.count(0);
        &*self.hub
    }

    /// The hub, for one call that writes `what`, where the fence is open.
    fn write(&self, what: &str) -> Result<&dyn Hub> {
        self.open(what)?;
        self.count(1);
        Ok(&*self.hub)
    }

    fn renew(&self, until: crate::Time) {
        if let Some(t) = self.until.lock().expect("fence").as_mut() {
            *t = until;
        }
    }

    fn close(&self) {
        *self.until.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn open(&self, what: &str) -> Result<()> {
        if self.free {
            return Ok(());
        }
        let until = *self.until.lock().expect("fence");
        match until {
            Some(t) if self.hub.clock().now() < t => Ok(()),
            _ => Err(HubError::Invalid(format!(
                "{what}: the retry or unskip that gave this message is over"
            ))),
        }
    }

    /// [`Self::open`] where `filters` open a note reader; a reader of events alone is a read.
    fn open_notes(&self, durable: &str, filters: &[String]) -> Result<()> {
        match filters.iter().any(|f| f.starts_with("note.")) {
            true => self.open(durable),
            false => Ok(()),
        }
    }
}

#[async_trait]
impl Hub for Fence {
    fn identity(&self) -> &str {
        self.hub.identity()
    }

    fn host(&self) -> Option<&str> {
        self.hub.host()
    }

    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.write(&request.env.kind)?.pass(request, host).await
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock()
    }

    async fn publish(&self, event: Draft) -> Result<SendReceipt> {
        self.write(&event.kind)?.publish(event).await
    }

    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        self.write(&note.kind)?.send_note(seat, note).await
    }

    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        self.write(&note.kind)?.send_note_to(seat, note).await
    }

    async fn request(&self, request: Draft, until: crate::Time) -> Result<Answer> {
        self.write(&request.kind)?.request(request, until).await
    }

    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        self.call().requests(unit).await
    }

    async fn addressed_requests(&self, unit: &str) -> Result<Deliveries> {
        self.call().addressed_requests(unit).await
    }

    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.write(&request.env.kind)?.answer(request, body).await
    }

    async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
        self.write(&request.env.kind)?
            .answer_once(request, body)
            .await
    }

    async fn answer_if_empty(&self, request: &Message, body: Value) -> Result<()> {
        self.write(&request.env.kind)?
            .answer_if_empty(request, body)
            .await
    }

    async fn replace_reply(&self, target: &ReplyTarget, body: Value) -> Result<()> {
        self.write(&target.kind)?.replace_reply(target, body).await
    }

    async fn answer_first(&self, request: &Message, body: Value) -> Result<bool> {
        self.write(&request.env.kind)?
            .answer_first(request, body)
            .await
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.open_notes(durable, filters)?;
        self.call().consume(durable, filters).await
    }

    async fn consume_with_start(
        &self,
        durable: &str,
        filters: &[String],
        start: Option<&crate::StartBack>,
    ) -> Result<Deliveries> {
        self.open_notes(durable, filters)?;
        self.call()
            .consume_with_start(durable, filters, start)
            .await
    }

    async fn note_inbox(&self, durable: &str, seat: &Seat) -> Result<crate::NoteInbox> {
        self.open(durable)?;
        self.call().note_inbox(durable, seat).await
    }

    async fn control_inbox(&self, durable: &str, name: &str) -> Result<crate::NoteInbox> {
        self.open(durable)?;
        self.call().control_inbox(durable, name).await
    }

    async fn expiring_note_inbox(
        &self,
        durable: &str,
        seat: &Seat,
        idle: std::time::Duration,
    ) -> Result<crate::NoteInbox> {
        self.open(durable)?;
        self.call().expiring_note_inbox(durable, seat, idle).await
    }

    async fn expiring_control_inbox(
        &self,
        durable: &str,
        name: &str,
        idle: std::time::Duration,
    ) -> Result<crate::NoteInbox> {
        self.open(durable)?;
        self.call()
            .expiring_control_inbox(durable, name, idle)
            .await
    }

    async fn note_readers(&self) -> Result<Vec<(String, Vec<String>)>> {
        self.call().note_readers().await
    }

    async fn retire_note_reader(
        &self,
        durable: &str,
        after: std::time::Duration,
        empty_only: bool,
    ) -> Result<bool> {
        self.open(durable)?;
        self.call()
            .retire_note_reader(durable, after, empty_only)
            .await
    }

    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.call().fetch(id).await
    }

    async fn read_at(&self, place: &Place) -> Result<Option<Message>> {
        self.call().read_at(place).await
    }

    async fn events_tail(&self) -> Result<Place> {
        self.call().events_tail().await
    }

    async fn events_fence(&self, marker: Draft) -> Result<crate::EventsFence> {
        self.write(&marker.kind)?.events_fence(marker).await
    }

    async fn stream_state(&self, of: &str) -> Result<crate::StreamState> {
        self.call().stream_state(of).await
    }

    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> Result<crate::EventStep> {
        self.call().event_next(filters, after, through).await
    }

    async fn event_batch(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
        limit: std::num::NonZeroUsize,
    ) -> Result<Vec<crate::EventStep>> {
        self.call()
            .event_batch(filters, after, through, limit)
            .await
    }

    async fn reader_state(
        &self,
        identity: &str,
        durable: &str,
        stream: &str,
    ) -> Result<Option<crate::ReaderState>> {
        self.call().reader_state(identity, durable, stream).await
    }

    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.call().settled(identity, durable, place).await
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.call().doc_get(name).await
    }

    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.call().doc_get_at(name, revision).await
    }

    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.write(name)?.doc_create(name, value).await
    }

    async fn doc_create_new(&self, name: &str, value: Value) -> Result<Revision> {
        self.write(name)?.doc_create_new(name, value).await
    }

    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.write(name)?.doc_update(name, value, revision).await
    }

    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.write(name)?.doc_delete(name, revision).await
    }

    async fn doc_purge_before(
        &self,
        name: &str,
        keep: Revision,
        created: crate::Time,
    ) -> Result<()> {
        self.write(name)?
            .doc_purge_before(name, keep, created)
            .await
    }

    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.call().doc_watch(name).await
    }

    async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
        self.call().doc_watch_all(prefix).await
    }

    async fn doc_hold(&self, prefix: &str) -> Result<crate::Held> {
        self.call().doc_hold(prefix).await
    }

    async fn doc_hold_keys(&self, prefix: &str) -> Result<crate::HeldKeys> {
        self.call().doc_hold_keys(prefix).await
    }

    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.call().doc_keys(prefix).await
    }

    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<crate::KeyPart> {
        self.call().doc_keys_from(prefix, from).await
    }

    async fn doc_list(&self, prefix: &str, reads: usize) -> Result<Vec<Doc>> {
        self.call().doc_list(prefix, reads).await
    }

    async fn doc_rows<'a>(&'a self, prefix: &str, reads: usize) -> Result<crate::DocRows<'a>> {
        self.call().doc_rows(prefix, reads).await
    }
}

/// The same JSON text, as a request is bound to: `0.0` and `-0.0` are equal values.
fn same(a: &Value, b: &Value) -> bool {
    let text = Value::to_string;
    a == b && text(a) == text(b)
}

/// What an override is answered where a document of the kit's own cannot be read: it is
/// refused, and stops nothing.
fn unread(e: HubError) -> Result<Option<Reply>> {
    match e {
        HubError::Invalid(why) => Ok(Some(Reply::refused(format!("cannot read {why}")))),
        e => Err(e),
    }
}

/// The answer that `record` gives, also when it is asked again. Done, it names what the
/// way set aside, as the record does.
fn answer_of(record: &Record) -> Reply {
    match record.outcome {
        Outcome::Refused => {
            Reply::refused(record.refusal.clone().unwrap_or_default()).with_reason()
        }
        Outcome::Done if record.changed.set_aside.is_empty() => Reply::done(),
        Outcome::Done => Reply::value(json!({ "set_aside": record.changed.set_aside })),
    }
}

fn to_value<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).expect("a shape of the kit is JSON")
}

#[cfg(test)]
mod tests {
    use futures::FutureExt as _;

    use super::*;
    use crate::hub::memory::{Ev, MemoryHub};

    fn inject_worker_request(
        hub: &MemoryHub,
        clock: &dyn Clock,
        id: &str,
        until: crate::Time,
    ) -> (Place, String) {
        inject_request(hub, clock, "req.worker.work", id, until)
    }

    fn inject_request(
        hub: &MemoryHub,
        clock: &dyn Clock,
        kind: &str,
        id: &str,
        until: crate::Time,
    ) -> (Place, String) {
        let (mut env, body) = Draft::new(kind, Value::Null)
            .id(id)
            .stamp("operator", clock);
        let subject = format!("_INBOX.operator.{id}");
        env.until = Some(until);
        env.reply = Some(subject.clone());
        let request = Message {
            env,
            body,
            place: Place::new("REQ", 0),
        };
        (hub.inject(&request.env.kind, request.encode()), subject)
    }

    #[tokio::test]
    async fn only_an_open_fence_allows_conditional_and_replacement_replies() {
        let (hub, clock) = MemoryHub::scripted();
        let until = clock.now() + chrono::Duration::minutes(1);
        let fence = Fence::new(Arc::new(hub.connect("worker")), until);
        let mut requests = fence.requests("worker").await.unwrap();
        let (_, subject) = inject_worker_request(&hub, &clock, "fenced", until);
        let delivery = requests.next().await.unwrap().unwrap();
        let request = delivery.message.as_ref().unwrap();
        let target = request.reply_target().unwrap();
        let body = |value: &str| Reply::value(value.into()).body(&request.env.id);
        fence.answer_once(request, body("first")).await.unwrap();
        fence
            .answer_if_empty(request, body("ignored"))
            .await
            .unwrap();
        assert_eq!(hub.replies().len(), 1);
        assert_eq!(hub.replies()[0].1.body, body("first"));
        fence
            .replace_reply(&target, body("replacement"))
            .await
            .unwrap();
        assert_eq!(hub.take_reply(&subject).unwrap().body, body("replacement"));

        fence.close();
        for refused in [
            fence.answer_once(request, body("closed")).await,
            fence.answer_if_empty(request, body("closed")).await,
            fence.replace_reply(&target, body("closed")).await,
        ] {
            assert!(matches!(refused, Err(HubError::Invalid(reason)) if reason.contains("unskip")));
        }
        assert!(hub.take_reply(&subject).is_none());
        delivery.ack().await.unwrap();
    }

    #[tokio::test]
    async fn the_unit_answer_hook_publishes_the_reply() {
        struct CustomAnswer;

        #[async_trait]
        impl Unit for CustomAnswer {
            async fn request(&self, _: &Ctx, _: &Message) -> Reply {
                Reply::value("request".into())
            }

            async fn answer(&self, ctx: &Ctx, msg: &Message, reply: Reply) -> Result<()> {
                assert_eq!(reply, Reply::value("request".into()));
                ctx.hub
                    .answer(msg, Reply::value("answer".into()).body(&msg.env.id))
                    .await
            }
        }

        let (hub, clock) = MemoryHub::scripted();
        let until = clock.now() + chrono::Duration::minutes(1);
        let (place, subject) = inject_worker_request(&hub, &clock, "custom", until);
        let mut running = Service::new("worker", "v1", Arc::new(hub.connect("worker")))
            .boot(clock.now(), None)
            .read_only(&["work"])
            .start(CustomAnswer)
            .await
            .unwrap();
        running.wait(|s| s.settled.contains(&place)).await;
        let reply = hub.take_reply(&subject).unwrap();
        assert_eq!(reply.body, Reply::value("answer".into()).body("custom"));
    }

    #[tokio::test]
    async fn deferring_a_reply_returns_only_its_delivery_until_retry() {
        #[derive(Default)]
        struct DeferOnce(std::sync::atomic::AtomicBool);

        #[async_trait]
        impl Unit for DeferOnce {
            async fn request(&self, _: &Ctx, msg: &Message) -> Reply {
                Reply::value(msg.env.id.clone().into())
            }

            async fn answer_or_later(
                &self,
                ctx: &Ctx,
                msg: &Message,
                reply: Reply,
            ) -> Result<bool> {
                use std::sync::atomic::Ordering;
                if msg.env.id == "defer" && !self.0.swap(true, Ordering::SeqCst) {
                    return Ok(false);
                }
                self.answer(ctx, msg, reply).await.map(|()| true)
            }
        }

        let (hub, clock) = MemoryHub::scripted();
        let until = clock.now() + chrono::Duration::minutes(1);
        let (deferred, first) = inject_worker_request(&hub, &clock, "defer", until);
        let (fresh, second) = inject_worker_request(&hub, &clock, "fresh", until);
        let retry = chrono::Duration::seconds(9);
        let mut running = Service::new("worker", "v1", Arc::new(hub.connect("worker")))
            .boot(clock.now(), None)
            .read_only(&["work"])
            .retry(retry)
            .start(DeferOnce::default())
            .await
            .unwrap();
        let status = running.wait(|s| s.settled.contains(&fresh)).await;
        assert_eq!(status.deferred, ["defer"]);
        assert_eq!(status.settled, [fresh]);
        let nak = Ev::Nak(retry.to_std().unwrap());
        assert_eq!(hub.events(&deferred), std::slice::from_ref(&nak));
        assert!(hub.take_reply(&first).is_none());
        assert_eq!(hub.take_reply(&second).unwrap().body["value"], "fresh");
        clock.advance(retry);
        let status = running.wait(|s| s.settled.contains(&deferred)).await;
        assert_eq!(status.answered, ["fresh", "defer"]);
        hub.until(|m| m.events(&deferred).contains(&Ev::Ack)).await;
        assert_eq!(hub.events(&deferred), [nak, Ev::Ack]);
        assert_eq!(hub.take_reply(&first).unwrap().body["value"], "defer");
    }

    #[tokio::test(start_paused = true)]
    async fn sixteen_slow_artifacts_leave_room_for_log_status_health_and_gate() {
        saturated_reads(chrono::Duration::seconds(9), true).await;
        saturated_reads(chrono::Duration::zero(), false).await;
    }

    async fn saturated_reads(retry: chrono::Duration, hold_return: bool) {
        struct Reader;

        #[async_trait]
        impl Unit for Reader {
            async fn request(&self, _: &Ctx, msg: &Message) -> Reply {
                Reply::value(msg.env.id.clone().into())
            }

            fn late_request(&self, _: &Message) -> Option<Reply> {
                Some(Reply::value("late hook".into()))
            }
        }

        let (hub, clock) = MemoryHub::scripted();
        let until = clock.now() + chrono::Duration::minutes(1);
        let mut held = Vec::new();
        for n in 0..16 {
            let id = format!("piece-{n}");
            let (place, subject) = inject_request(&hub, &clock, "req.worker.artifact", &id, until);
            held.push((place, hub.gate(&format!("answer:{subject}"))));
        }
        let mut running = Service::new("worker", "v1", Arc::new(hub.connect("worker")))
            .boot(clock.now(), None)
            .read_only(&["artifact", "log", "status"])
            .retry(retry)
            .start(Reader)
            .await
            .unwrap();
        for (_, gate) in &held {
            gate.reached().await;
        }
        let (extra, inbox) = inject_request(&hub, &clock, "req.worker.artifact", "extra", until);
        let last = hub.gate(&format!("answer:{inbox}"));
        let delay = retry.max(chrono::Duration::seconds(1));
        let nak = Ev::Nak(delay.to_std().unwrap());
        let returning = hold_return.then(|| hub.gate(&format!("nak:{extra}")));
        if let Some(gate) = &returning {
            gate.reached().await;
        } else {
            hub.until(|m| !m.events(&extra).is_empty()).await;
            assert_eq!(hub.events(&extra), std::slice::from_ref(&nak));
        }
        assert_eq!(running.status().deferred, ["extra"]);
        assert!(hub.take_reply(&inbox).is_none());

        // The gate uses the serial, claimed path. Health is the kit's own.
        let deadline = clock.now() + chrono::Duration::seconds(5);
        for (kind, id) in [
            ("req.worker.log", "log"),
            ("req.worker.status", "status"),
            ("req.worker.health", "health"),
            ("req.worker.run", "gate"),
        ] {
            let (place, subject) = inject_request(&hub, &clock, kind, id, deadline);
            running.wait(|s| s.settled.contains(&place)).await;
            let reply = hub.take_reply(&subject).unwrap();
            assert_eq!(reply.body["state"], "done", "{id}");
            if id == "health" {
                assert_eq!(reply.body["value"]["unit"], "worker");
            } else {
                assert_eq!(reply.body["value"], id);
            }
            clock.advance(chrono::Duration::milliseconds(100));
        }
        assert!(clock.now() < deadline);
        let (expired, subject) =
            inject_request(&hub, &clock, "req.worker.artifact", "expired", clock.now());
        hub.until(|m| !m.events(&expired).is_empty()).await;
        assert_eq!(hub.events(&expired), [Ev::Ack]);
        assert_eq!(hub.take_reply(&subject).unwrap().body["value"], "late hook");
        if let Some(gate) = returning {
            assert!(hub.events(&extra).is_empty());
            gate.open();
            hub.until(|m| m.events(&extra).contains(&nak)).await;
        }
        for (place, gate) in held {
            assert!(hub.events(&place).is_empty());
            gate.open();
            hub.until(|m| m.events(&place).contains(&Ev::Ack)).await;
        }
        clock.advance(delay);
        last.reached().await;
        let mut stop = Box::pin(running.stop());
        assert!(stop.as_mut().now_or_never().is_none());
        last.open();
        stop.await.unwrap();
        assert_eq!(hub.events(&extra), [nak, Ev::Ack]);
        assert_eq!(hub.take_reply(&inbox).unwrap().body["value"], "extra");
    }

    #[tokio::test(start_paused = true)]
    async fn read_ack_failure_finishes_the_claimed_write_and_returns_a_held_sibling() {
        struct Writer;

        #[async_trait]
        impl Unit for Writer {
            async fn request(&self, ctx: &Ctx, msg: &Message) -> Reply {
                if msg.env.kind == "req.worker.run" {
                    assert!(ctx.hub.doc_get("doc.worker.input").await.unwrap().is_none());
                }
                Reply::done()
            }
        }

        for stopping in [false, true] {
            let (hub, clock) = MemoryHub::scripted();
            let until = clock.now() + chrono::Duration::minutes(1);
            // Leave this first delivery blocked even after the write finishes.
            let (sibling, subject) = inject_worker_request(&hub, &clock, "sibling", until);
            let held = hub.gate(&format!("answer:{subject}"));
            let (read, inbox) = inject_worker_request(&hub, &clock, "read", until);
            let answer = hub.gate(&format!("answer:{inbox}"));
            hub.cut(&format!("ack:{read}"), 0);
            let write = hub.gate("get:doc.worker.input");
            let mut running = Service::new("worker", "v1", Arc::new(hub.connect("worker")))
                .boot(clock.now(), None)
                .read_only(&["work"])
                .start(Writer)
                .await
                .unwrap();
            held.reached().await;
            answer.reached().await;
            let (gate, reply) = inject_request(&hub, &clock, "req.worker.run", "gate", until);
            write.reached().await;
            let (later, _) = inject_request(&hub, &clock, "req.worker.run", "later", until);
            if stopping {
                running.stop.take().unwrap().send(()).unwrap();
            }
            answer.open();
            running.wait(|s| s.settled.contains(&read)).await;
            assert!(hub.events(&gate).is_empty());
            write.open();
            let error = running.ended().await.unwrap_err();
            assert!(matches!(error, HubError::Unreachable { reason, .. }
                if reason == format!("cut at ack:{read}")));
            assert_eq!(hub.events(&gate), [Ev::Ack]);
            assert_eq!(hub.take_reply(&reply).unwrap().body["state"], "done");
            assert!(hub.events(&later).is_empty());
            assert!(hub.take_reply(&subject).is_none());
            assert!(hub.events(&sibling).is_empty());
            let mut requests = hub.connect("worker").requests("worker").await.unwrap();
            let again = requests.next().await.unwrap().unwrap();
            assert_eq!(again.place(), &sibling);
            assert_eq!(again.delivered, 2);
            again.ack().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_late_read_only_request_can_override_the_late_refusal() {
        struct Late;

        #[async_trait]
        impl Unit for Late {
            async fn request(&self, _: &Ctx, _: &Message) -> Reply {
                Reply::value("in time".into())
            }

            fn late_request(&self, msg: &Message) -> Option<Reply> {
                (msg.env.id == "override-late").then(|| Reply::value("late hook".into()))
            }
        }

        let (hub, clock) = MemoryHub::scripted();
        let until = clock.now() + chrono::Duration::seconds(1);
        let (_, custom) = inject_worker_request(&hub, &clock, "override-late", until);
        let (_, default) = inject_worker_request(&hub, &clock, "default-late", until);
        clock.set(until);
        let (last, on_time) = inject_worker_request(
            &hub,
            &clock,
            "on-time",
            until + chrono::Duration::seconds(1),
        );
        let mut running = Service::new("worker", "v1", Arc::new(hub.connect("worker")))
            .boot(clock.now(), None)
            .read_only(&["work"])
            .start(Late)
            .await
            .unwrap();
        running.wait(|s| s.settled.contains(&last)).await;
        assert_eq!(hub.take_reply(&custom).unwrap().body["value"], "late hook");
        assert_eq!(hub.take_reply(&default).unwrap().body["reason"], LATE);
        assert_eq!(hub.take_reply(&on_time).unwrap().body["value"], "in time");
    }

    #[test]
    fn a_full_count_stays_and_never_has_more_writes_than_calls() {
        let (hub, clock) = MemoryHub::scripted();
        let fence = Fence::new(Arc::new(hub.connect("worker")), clock.now());
        *fence.count.lock().unwrap() = (u32::MAX - 1, 7);
        fence.count(0);
        assert_eq!(fence.counted(), (u32::MAX, 7));
        fence.count(1);
        assert_eq!(fence.counted(), (u32::MAX, 8));
        *fence.count.lock().unwrap() = (u32::MAX, u32::MAX);
        fence.count(1);
        assert_eq!(fence.counted(), (u32::MAX, u32::MAX));
    }

    #[tokio::test(start_paused = true)]
    async fn answer_once_and_doc_keys_from_are_counted_and_fenced() {
        let (hub, clock) = MemoryHub::scripted();
        let until = clock.now() + chrono::Duration::minutes(1);
        let client: Arc<dyn Hub> = Arc::new(hub.connect("worker"));
        client
            .doc_create("doc.worker.a", Value::Null)
            .await
            .unwrap();
        let mut requests = client.requests("worker").await.unwrap();
        let (_, subject) = inject_worker_request(&hub, &clock, "fenced", until);
        let delivery = requests.next().await.unwrap().unwrap();
        let request = delivery.message.as_ref().unwrap();
        let body = |value: &str| Reply::value(value.into()).body(&request.env.id);

        let fence = Fence::new(client.clone(), until);
        assert_eq!(fence.counted(), (0, 0));
        let part = fence.doc_keys_from("doc.worker.", None).await.unwrap();
        assert_eq!(part.names, ["doc.worker.a"]);
        assert_eq!(fence.counted(), (1, 0));
        fence.answer_once(request, body("first")).await.unwrap();
        assert_eq!(fence.counted(), (2, 1));
        assert_eq!(hub.take_reply(&subject).unwrap().body, body("first"));

        fence.close();
        assert!(matches!(
            fence.answer_once(request, body("closed")).await,
            Err(HubError::Invalid(reason)) if reason.contains("unskip")
        ));
        assert_eq!(fence.counted(), (2, 1));
        assert!(hub.take_reply(&subject).is_none());
        let part = fence.doc_keys_from("doc.worker.", None).await.unwrap();
        assert_eq!(part.names, ["doc.worker.a"]);
        assert_eq!(fence.counted(), (3, 1));
        delivery.ack().await.unwrap();

        struct UsesBoth(Message);

        #[async_trait]
        impl Unit for UsesBoth {
            async fn handle(&self, ctx: &Ctx, _: &Message) -> Handled {
                let part = ctx.hub.doc_keys_from("doc.worker.", None).await.unwrap();
                assert_eq!(part.names, ["doc.worker.a"]);
                let reply = Reply::value("handled".into()).body(&self.0.env.id);
                ctx.hub.answer_once(&self.0, reply).await.unwrap();
                Handled::Done
            }
        }

        let (_, handled_subject) = inject_worker_request(&hub, &clock, "worked", until);
        let delivery = requests.next().await.unwrap().unwrap();
        let pending = delivery.message.clone().unwrap();
        drop(requests);
        let mut running = Service::new("worker", "v1", client.clone())
            .boot(clock.now(), None)
            .consume(&["evt.worker.x"])
            .start(UsesBoth(pending))
            .await
            .unwrap();
        let draft = Draft::new("evt.worker.x", Value::Null).id("m1");
        client.publish(draft).await.unwrap();
        let status = running.wait(|s| s.handled.len() == 1).await;
        assert_eq!(
            status.worked[0].cost,
            Cost {
                ms: 0,
                hub_calls: 2,
                writes: 1,
            }
        );
        assert_eq!(
            hub.take_reply(&handled_subject).unwrap().body,
            Reply::value("handled".into()).body("worked")
        );
        running.stop().await.unwrap();
        delivery.ack().await.unwrap();
    }

    #[tokio::test]
    async fn only_an_open_fence_allows_deletion() {
        let (hub, clock) = crate::hub::memory::MemoryHub::scripted();
        let fence = Fence::new(
            Arc::new(hub.connect("worker")),
            clock.now() + chrono::Duration::seconds(1),
        );
        let name = "doc.worker.part";
        let first = fence.doc_create(name, Value::Null).await.unwrap();
        fence.doc_delete(name, first).await.unwrap();
        let next = fence.doc_create(name, Value::Null).await.unwrap();
        fence.close();
        assert!(matches!(
            fence.doc_delete(name, next).await,
            Err(HubError::Invalid(reason)) if reason.contains("unskip")
        ));
        assert_eq!(fence.doc_get(name).await.unwrap().unwrap().revision, next);
    }

    #[tokio::test]
    async fn a_fence_passes_on_the_state_of_a_stream() {
        let (hub, clock) = crate::hub::memory::MemoryHub::scripted();
        let hub: Arc<dyn Hub> = Arc::new(hub.connect("worker"));
        let fence = Fence::new(hub.clone(), clock.now());
        hub.doc_create("doc.worker.part", Value::Null)
            .await
            .unwrap();
        for of in ["evt.>", "doc.worker.part"] {
            let state = fence.stream_state(of).await.unwrap();
            assert_eq!(state, hub.stream_state(of).await.unwrap());
        }
        // A read, so also once the fence is closed.
        fence.close();
        assert_eq!(fence.stream_state("doc.worker.>").await.unwrap().last, 1);
    }

    #[tokio::test]
    async fn only_an_open_fence_takes_a_fence_of_the_events() {
        let (hub, clock) = crate::hub::memory::MemoryHub::scripted();
        let hub: Arc<dyn Hub> = Arc::new(hub.connect("worker"));
        let fence = Fence::new(hub.clone(), clock.now() + chrono::Duration::seconds(1));
        let marker = || Draft::new("evt.worker.fence", Value::Null);
        let taken = fence.events_fence(marker()).await.unwrap();
        assert_eq!(taken.seq, hub.events_tail().await.unwrap().seq);
        fence.close();
        assert!(fence.events_fence(marker()).await.is_err());
        assert_eq!(hub.events_tail().await.unwrap().seq, taken.seq);
    }

    /// Each open of a note reader changes its limit, so a newer owner's retirement could be
    /// undone by an attempt that is over.
    #[tokio::test]
    async fn a_closed_fence_opens_and_retires_no_note_reader() {
        let (hub, clock) = crate::hub::memory::MemoryHub::scripted();
        let hub: Arc<dyn Hub> = Arc::new(hub.connect("worker"));
        let fence = Fence::new(hub.clone(), clock.now() + chrono::Duration::seconds(1));
        let seat = Seat::from_key("control.desk").unwrap();
        let (notes, events) = (seat.note_filters().unwrap(), ["evt.>".to_owned()]);
        let idle = std::time::Duration::from_secs(60);
        let calls = async || {
            [
                fence.note_inbox("a", &seat).await.map(drop),
                fence.control_inbox("b", "desk").await.map(drop),
                fence.expiring_note_inbox("c", &seat, idle).await.map(drop),
                (fence.expiring_control_inbox("d", "desk", idle).await).map(drop),
                fence.consume("e", &notes).await.map(drop),
                (fence.consume_with_start("f", &notes, None).await).map(drop),
                fence.retire_note_reader("a", idle, false).await.map(drop),
            ]
        };
        assert_eq!(calls().await, [const { Ok(()) }; 7]);
        let before = hub.note_readers().await.unwrap();
        assert_eq!(before.len(), 6);
        fence.close();
        for refused in calls().await {
            assert!(matches!(refused, Err(HubError::Invalid(why)) if why.contains("unskip")));
        }
        // Reads go on.
        assert_eq!(fence.note_readers().await.unwrap(), before);
        fence.consume("events", &events).await.map(drop).unwrap();
        let started = fence.consume_with_start("events", &events, None).await;
        started.map(drop).unwrap();
    }

    /// A request that is refused as late, the refusal held at the hub while it is asked
    /// again and done, through a wrapper of the hub that passes `answer` on and knows of
    /// no rule: the hub keeps the later answer (hgl-ai#3236).
    #[tokio::test]
    async fn a_late_refusal_through_a_wrapper_leaves_the_later_answer() {
        struct Does;
        #[async_trait]
        impl Unit for Does {
            async fn request(&self, _: &Ctx, _: &Message) -> Reply {
                Reply::value("did".into())
            }
        }
        const REPLY: &str = "_INBOX.operator.again";
        let (hub, clock) = crate::hub::memory::MemoryHub::scripted();
        let start = async || {
            let wrapper = Fence::new(
                Arc::new(hub.connect("worker")),
                clock.now() + chrono::Duration::days(1),
            );
            let service = Service::new("worker", "v1", Arc::new(wrapper)).boot(clock.now(), None);
            service.start(Does).await.unwrap()
        };
        let ask = || {
            let until = utc_stamp(clock.now() + chrono::Duration::hours(1));
            let env = serde_json::json!({ "id": "r1", "kind": "req.worker.work", "v": 1,
                "sender": "operator", "time": "20261218T000000Z", "until": until,
                "reply": REPLY });
            let ask = serde_json::json!({ "env": env, "body": {} });
            hub.inject("req.worker.work", serde_json::to_vec(&ask).unwrap())
        };
        let earlier = ask();
        clock.advance(chrono::Duration::hours(2));
        let held = hub.gate(&format!("answer:{REPLY}"));
        let mut first = start().await;
        held.reached().await;
        let later = ask();
        let mut second = start().await;
        second.wait(|s| s.settled.contains(&later)).await;
        held.open();
        first.wait(|s| s.settled.contains(&earlier)).await;
        let kept = hub.take_reply(REPLY).unwrap();
        assert_eq!(Reply::of(&kept.body).unwrap().1, Reply::value("did".into()));
    }

    /// v2's `main.rs::version_only_abbreviates_a_stamped_build`.
    #[test]
    fn version_only_abbreviates_a_stamped_build() {
        assert_eq!(version("3.0.0", None), "3.0.0");
        assert_eq!(
            version("3.0.0", Some("0123456789abcdef0123456789abcdef01234567")),
            "3.0.0 (0123456789ab)"
        );
        assert!(is_head("0123456789abcdef0123456789abcdef01234567"));
        assert!(!is_head("0123456789ABCDEF0123456789abcdef01234567"));
    }

    #[test]
    fn a_status_keeps_its_last_entries() {
        let mut s = Status::default();
        for n in 0..5 {
            s.answered.push(n.to_string());
            s.settled.push(Place::new("REQ", n));
        }
        s.trim(2);
        assert_eq!(s.answered, ["3", "4"]);
        assert_eq!(s.settled, [Place::new("REQ", 3), Place::new("REQ", 4)]);
    }

    /// Says that it has a message, and holds it until it is let go.
    #[derive(Clone, Default)]
    struct Slow {
        began: Arc<tokio::sync::Notify>,
        go: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl Unit for Slow {
        async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
            self.began.notify_one();
            self.go.notified().await;
            Handled::Done
        }
    }

    /// The hub in memory with `worker`, and an empty host file of the test's own.
    struct Bench {
        hub: Arc<dyn Hub>,
        clock: crate::clock::ScriptedClock,
        dir: crate::testing::hub_process::OwnedDir,
    }

    impl Bench {
        fn new() -> Self {
            let (hub, clock) = crate::hub::memory::MemoryHub::scripted();
            let dir = crate::testing::hub_process::OwnedDir::new("kit-stop").unwrap();
            std::fs::write(dir.path().join("host.toml"), "").unwrap();
            let hub = Arc::new(hub.connect("worker"));
            Self { hub, clock, dir }
        }

        async fn start(&self, unit: &(impl Unit + Clone)) -> Running {
            Service::new("worker", "v1", self.hub.clone())
                .boot(self.clock.now(), None)
                .host_file(&self.dir.path().join("host.toml"))
                .consume(&["evt.worker.x"])
                .start(unit.clone())
                .await
                .unwrap()
        }

        async fn publish(&self) -> Place {
            let draft = Draft::new("evt.worker.x", serde_json::json!({}));
            self.hub.publish(draft).await.unwrap().place
        }
    }

    fn done(s: &Status) -> Vec<Place> {
        s.handled.iter().map(|h| h.0.clone()).collect()
    }

    #[tokio::test]
    async fn a_stop_has_no_limit_until_the_signal_then_takes_the_current_stop_for() {
        let bench = Bench::new();
        let slow = Slow::default();
        let running = bench.start(&slow).await;
        let first = bench.publish().await;
        slow.began.notified().await;
        let (signal, asked) = oneshot::channel();
        let mut stop = std::pin::pin!(running.stop_in_time_on(async { asked.await.unwrap() }));
        assert!(futures::poll!(&mut stop).is_pending());
        bench.clock.advance(chrono::Duration::hours(2));
        assert!(futures::poll!(&mut stop).is_pending());
        std::fs::write(
            bench.dir.path().join("host.toml"),
            "[kit]\nstop_for = \"2s\"\n",
        )
        .unwrap();
        signal.send(()).unwrap();
        assert!(futures::poll!(&mut stop).is_pending());
        bench.clock.advance(chrono::Duration::seconds(1));
        assert!(futures::poll!(&mut stop).is_pending());
        bench.clock.advance(chrono::Duration::seconds(1));
        stop.await.unwrap();
        assert!(!bench.hub.settled("worker", "worker", &first).await.unwrap());
    }

    /// Never done with its message. Dropped at it, it gives something back, which takes
    /// until it is let go.
    #[derive(Clone, Default)]
    struct Returning {
        began: Arc<tokio::sync::Notify>,
        dropped: Arc<tokio::sync::Notify>,
        go: Arc<tokio::sync::Notify>,
    }

    struct Back(Returning);

    impl Drop for Back {
        fn drop(&mut self) {
            let go = self.0.go.clone();
            crate::hub::returns::begin(async move { go.notified().await });
            self.0.dropped.notify_one();
        }
    }

    #[async_trait]
    impl Unit for Returning {
        async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
            let _back = Back(self.clone());
            self.began.notify_one();
            std::future::pending().await
        }
    }

    /// At the deadline, the last good `stop_for` after a bad edit, the work is cut and its
    /// return waited for. An `end` that comes during that wait still ends the service.
    #[tokio::test(start_paused = true)]
    async fn a_stop_in_time_unless_waits_for_a_return_until_its_end_comes() {
        for lost in [false, true] {
            let bench = Bench::new();
            let host = bench.dir.path().join("host.toml");
            std::fs::write(&host, "[kit]\nstop_for = \"2s\"\n").unwrap();
            let unit = Returning::default();
            let running = bench.start(&unit).await;
            let status = running.status.clone();
            let first = bench.publish().await;
            unit.began.notified().await;
            std::fs::write(&host, "[kit]\nstop_for = \"0s\"\n").unwrap();
            let (lose, end) = oneshot::channel::<()>();
            let end = async { end.await.unwrap() };
            let mut stop = std::pin::pin!(running.stop_in_time_unless(end));
            assert!(futures::poll!(&mut stop).is_pending());
            bench.clock.advance(chrono::Duration::seconds(2));
            assert!(futures::poll!(&mut stop).is_pending());
            unit.dropped.notified().await;
            assert!(futures::poll!(&mut stop).is_pending());
            if lost {
                // The return is still pending: only `end` ends the stop.
                lose.send(()).unwrap();
                assert!(stop.await.is_none());
            } else {
                unit.go.notify_one();
                stop.await.expect("no end came").unwrap();
            }
            // The runner is gone.
            assert!(status.has_changed().is_err());
            let settled = bench.hub.settled("worker", "worker", &first).await;
            assert!(!settled.unwrap());
        }
    }

    /// With the clock still, only `end` can end the blocked work. Its task is gone then.
    #[tokio::test(start_paused = true)]
    async fn a_stop_in_time_unless_ends_blocked_work_at_its_end() {
        let bench = Bench::new();
        let unit = Returning::default();
        let running = bench.start(&unit).await;
        let status = running.status.clone();
        let first = bench.publish().await;
        unit.began.notified().await;
        let (lose, end) = oneshot::channel::<()>();
        let end = async { end.await.unwrap() };
        let mut stop = std::pin::pin!(running.stop_in_time_unless(end));
        assert!(futures::poll!(&mut stop).is_pending());
        lose.send(()).unwrap();
        assert!(stop.await.is_none());
        assert!(unit.dropped.notified().now_or_never().is_some());
        assert!(status.has_changed().is_err());
        assert!(!bench.hub.settled("worker", "worker", &first).await.unwrap());
    }

    /// Up to the last good `stop_for` nothing cuts the work, and once it is done the stop
    /// ends as `stop_in_time` does. A cut sent before would come first, and the message
    /// would not be settled.
    #[tokio::test(start_paused = true)]
    async fn a_stop_in_time_unless_lets_the_work_finish() {
        let bench = Bench::new();
        let host = bench.dir.path().join("host.toml");
        std::fs::write(&host, "[kit]\nstop_for = \"2s\"\n").unwrap();
        let slow = Slow::default();
        let running = bench.start(&slow).await;
        let first = bench.publish().await;
        slow.began.notified().await;
        std::fs::write(&host, "[kit]\nstop_for = \"0s\"\n").unwrap();
        let mut stop = std::pin::pin!(running.stop_in_time_unless(std::future::pending()));
        assert!(futures::poll!(&mut stop).is_pending());
        bench.clock.advance(chrono::Duration::seconds(1));
        assert!(futures::poll!(&mut stop).is_pending());
        slow.go.notify_one();
        stop.await.expect("no end came").unwrap();
        assert!(bench.hub.settled("worker", "worker", &first).await.unwrap());
    }

    #[tokio::test]
    async fn a_stop_waits_for_the_readers_without_timing_them() {
        let bench = Bench::new();
        let mut running = bench.start(&Slow::default()).await;
        let (release, drain) = oneshot::channel();
        let work = running.task;
        running.task = tokio::spawn(async move {
            let ended = work.await.unwrap();
            drain.await.unwrap();
            ended
        });
        running.stop.take().unwrap().send(()).unwrap();
        running.cut.as_mut().unwrap().closed().await;
        let mut stop =
            std::pin::pin!(running.stop_in_time_on(async { panic!("work already ended") }));
        assert!(futures::poll!(&mut stop).is_pending());
        release.send(()).unwrap();
        stop.await.unwrap();
    }

    /// A service asked to stop in the middle of a message, by what stands for SIGTERM or by
    /// its program. In time it finishes the message; else the next process has it with no
    /// wait: the clock stands still from then on. The message after it is begun in neither
    /// case, though it is there as the first one ends.
    #[tokio::test]
    async fn asked_to_stop_it_finishes_its_message_in_time_or_gives_it_back() {
        for (in_time, signal) in [(true, true), (false, true), (true, false), (false, false)] {
            let bench = Bench::new();
            let slow = Slow::default();
            let running = bench.start(&slow).await;
            let status = running.status.clone();
            let first = bench.publish().await;
            slow.began.notified().await;
            let second = bench.publish().await;
            let mut stopped = if signal {
                running.join_or(std::future::ready(())).boxed()
            } else {
                running.stop_in_time().boxed()
            };
            assert!(futures::poll!(&mut stopped).is_pending());
            // Up to the end of its time nothing cuts it short.
            let most = stopping::DEFAULT as i64;
            bench.clock.advance(chrono::Duration::seconds(most - 1));
            assert!(futures::poll!(&mut stopped).is_pending());
            if !in_time {
                bench.clock.advance(chrono::Duration::seconds(1));
                assert!(futures::poll!(&mut stopped).is_pending());
            }
            // Out of time, the unit could go on in the same poll as it is cut short.
            slow.go.notify_one();
            stopped.await.unwrap();
            let all = [first, second];
            let ours = usize::from(in_time);
            assert_eq!(done(&status.borrow()), all[..ours]);
            for (n, place) in all.iter().enumerate() {
                let settled = bench.hub.settled("worker", "worker", place).await;
                assert_eq!(settled.unwrap(), n < ours);
            }
            let quick = Slow::default();
            let mut next = bench.start(&quick).await;
            for _ in ours..all.len() {
                quick.began.notified().await;
                quick.go.notify_one();
            }
            let status = next.wait(|s| s.handled.len() == all.len() - ours).await;
            assert_eq!(done(&status), all[ours..]);
            next.stop().await.unwrap();
        }
    }

    /// An idle service that finds the stop and a message in one poll begins no work. Many
    /// times, as a choice between the two at random would often be right.
    #[tokio::test]
    async fn a_stop_comes_before_a_message_that_is_there_as_soon() {
        for _ in 0..32 {
            let bench = Bench::new();
            let slow = Slow::default();
            slow.go.notify_one();
            let mut running = bench.start(&slow).await;
            let first = bench.publish().await;
            running.wait(|s| done(s) == [first.clone()]).await;
            let status = running.status.clone();
            let second = {
                // Neither lets the service run.
                let mut publish = Box::pin(bench.publish());
                let std::task::Poll::Ready(place) = futures::poll!(&mut publish) else {
                    panic!("the hub in memory waits")
                };
                place
            };
            slow.go.notify_one();
            running.join_or(std::future::ready(())).await.unwrap();
            assert_eq!(done(&status.borrow()), [first]);
            let settled = bench.hub.settled("worker", "worker", &second).await;
            assert!(!settled.unwrap());
        }
    }

    /// A service that has ended by itself does not listen: its program may go on for long.
    #[tokio::test]
    async fn one_that_has_ended_waits_for_no_signal() {
        let bench = Bench::new();
        let mut running = bench.start(&Slow::default()).await;
        let _ = running.stop.take().unwrap().send(());
        running.wait(|_| false).await;
        let asked = async { panic!("it listens") };
        running.join_or(asked).await.unwrap();
    }

    /// v2's `upgrade.rs::a_stop_lets_the_running_unit_finish_and_starts_no_other`, on
    /// events in place of paused time.
    #[tokio::test]
    async fn a_stop_lets_the_running_unit_finish_and_starts_no_other() {
        let gate = Quiesce::default();
        let done = std::sync::Mutex::new(Vec::new());
        let (in_second, second_runs) = oneshot::channel::<()>();
        let (finish, finish_rx) = oneshot::channel::<()>();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let mut in_second = Some(in_second);
        let mut finish_rx = Some(finish_rx);
        let work = async {
            for n in 0..10 {
                let _unit = gate.unit().await;
                if n == 1 {
                    // The stop comes while the second unit runs.
                    in_second.take().unwrap().send(()).unwrap();
                    finish_rx.take().unwrap().await.unwrap();
                }
                done.lock().unwrap().push(n);
            }
        };
        let (seen_tx, seen) = oneshot::channel::<()>();
        // The stop queues for the gate in the same poll as it is seen.
        let stop = async {
            stop_rx.await.unwrap();
            seen_tx.send(()).unwrap();
        };
        let drive = async {
            second_runs.await.unwrap();
            stop_tx.send(()).unwrap();
            seen.await.unwrap();
            finish.send(()).unwrap();
        };
        let (out, ()) = tokio::join!(until_stopped(&gate, work, stop), drive);
        assert_eq!(out, None);
        assert_eq!(*done.lock().unwrap(), vec![0, 1]);
        // Work that ends on its own is returned.
        assert_eq!(
            until_stopped(&gate, async { 7 }, std::future::pending()).await,
            Some(7)
        );
    }

    #[test]
    fn route_origins_match_by_origin_round_trip_and_stay_bounded() {
        let base = crate::Time::UNIX_EPOCH + chrono::Duration::nanoseconds(123_456_789);
        let msg = |seq: u64, at: Option<crate::Time>| {
            let mut place = Place::new("REQ", seq);
            if let Some(t) = at {
                place = place.with_accepted_at(t);
            }
            let wire = json!({
                "env": {
                    "id": "r1",
                    "kind": "req.worker.work",
                    "v": 1,
                    "time": utc_stamp(base),
                    "sender": "asker",
                },
                "body": {},
            });
            Message::from_value(wire, place).unwrap()
        };
        let mut route = Route {
            host: "host-a".into(),
            passed: true,
            taken: true,
            moves: 0,
            from: Some(Place::new("REQ", 1)),
            accepted_at: Some(base),
            origins: BTreeMap::new(),
            refused: None,
        };
        // `from` itself is not duplicated into `origins`, and a missing time makes no write.
        assert!(!route.record_origin(&msg(1, Some(base))));
        assert!(!route.record_origin(&msg(2, None)));
        assert!(route.origins.is_empty());
        assert_eq!(route.accepted_at_for(Some(1)), Some(base));
        assert_eq!(route.accepted_at_for(Some(2)), None);
        assert_eq!(route.accepted_at_for(None), None);

        // Recording later originals is idempotent and survives JSON round-trip.
        let t5 = base + chrono::Duration::seconds(5);
        assert!(route.record_origin(&msg(5, Some(t5))));
        assert!(!route.record_origin(&msg(5, Some(t5))));
        let encoded = serde_json::to_value(&route).unwrap();
        let decoded: Route = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, route);
        assert_eq!(decoded.accepted_at_for(Some(1)), Some(base));
        assert_eq!(decoded.accepted_at_for(Some(5)), Some(t5));

        // Filling past `MAX_ORIGINS` evicts the oldest kept sequences and ignores older ones.
        for n in 10..(10 + Route::MAX_ORIGINS as u64 + 5) {
            let t = base + chrono::Duration::seconds(n as i64);
            assert!(route.record_origin(&msg(n, Some(t))));
        }
        assert_eq!(route.origins.len(), Route::MAX_ORIGINS);
        assert_eq!(route.accepted_at_for(Some(5)), None);
        assert!(!route.record_origin(&msg(5, Some(t5))));
        let newest = 10 + Route::MAX_ORIGINS as u64 + 4;
        assert_eq!(
            route.accepted_at_for(Some(newest)),
            Some(base + chrono::Duration::seconds(newest as i64))
        );
    }
}
