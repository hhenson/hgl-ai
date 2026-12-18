//! Runs a unit that is a service: connect, `evt.<unit>.up`, `req.<unit>.health` and
//! `req.<unit>.override` with the unit's own ways and the two that every service has
//! (`skip`, `unskip`). Keeps `doc.<unit>.aside.<id>`, publishes `evt.<unit>.override`
//! and records each override once for its id in `doc.<unit>.override.<id>`. Its first
//! write for an override, before anything is done, is `doc.<unit>.override-claim.<id>`.
//!
//! A message that the unit cannot get past stays where it is and is tried again on the
//! hub's clock, so nothing behind it is lost; `skip` sets it aside (v2's dead-letter
//! `term` with the message kept, `crates/bus/src/inbox_release.rs`) and the unit goes
//! on. The build stamp, the start time and the stop between units of work are v2's
//! (`crates/bus/src/upgrade.rs`).

use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::Value;
use tokio::sync::{oneshot, watch};

use crate::clock::{Clock, UtcClock, utc_stamp};
use crate::hub::{
    Deliveries, Delivery, Draft, Hub, HubError, Message, Place, Result, is_id, new_id,
};
use crate::way::{
    self, Aside, Changed, Check, Claim, NO_REASON, Outcome, Override, Record, Reply, SKIP, UNSKIP,
    Up, WayOutcome,
};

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
        out = work => Some(out),
        _idle = idle => None,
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
    /// Checks of the unit's own, after the kit's.
    async fn checks(&self, _ctx: &Ctx) -> Vec<Check> {
        Vec::new()
    }

    /// One message that the service consumes. It may come twice: key the work by its id.
    async fn handle(&self, _ctx: &Ctx, msg: &Message) -> Handled {
        Handled::Refused(format!("{} is not read here", msg.env.kind))
    }

    /// One request of the unit's own, `req.<unit>.<name>`. It may come twice.
    async fn request(&self, _ctx: &Ctx, msg: &Message) -> Reply {
        Reply::refused(format!("{} is not a request of this unit", msg.env.kind))
    }

    /// One of the unit's own ways out, as its card lists them, for the override request
    /// `req`: its envelope's `id` and `sender`, and `ov`, its body, checked. It may run
    /// twice for one request id, so a way that writes names `req.env.id` in its write, by
    /// the kit's put-if-revision; a way that obeys only some senders checks
    /// `req.env.sender`.
    async fn way(&self, _ctx: &Ctx, _req: &Message, ov: &Override) -> WayOutcome {
        WayOutcome::Refused(format!("{} is not a way of this unit", ov.way))
    }
}

/// What a running service has done, for a test to wait on. Each list keeps the last
/// [`Service::history`] entries only, so a service that runs long holds no more.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    /// Each consumed message's place, id and what the unit did, in order.
    pub handled: Vec<(Place, String, Handled)>,
    /// The message that the unit cannot get past, with why.
    pub stuck: Option<(String, String)>,
    /// The ids of the requests answered.
    pub answered: Vec<String>,
    /// The places of the requests that the kit cannot read: acknowledged, unanswered.
    pub unread: Vec<Place>,
    /// The place of each request settled: answered, or acknowledged as unread.
    pub settled: Vec<Place>,
    /// The ids of the overrides left for the instance that holds their message.
    pub deferred: Vec<String>,
}

impl Status {
    fn trim(&mut self, keep: usize) {
        fn last<T>(v: &mut Vec<T>, keep: usize) {
            if v.len() > keep {
                v.drain(..v.len() - keep);
            }
        }
        last(&mut self.handled, keep);
        last(&mut self.answered, keep);
        last(&mut self.unread, keep);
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
    ways: Vec<String>,
    boot: Option<crate::Time>,
    host: Option<String>,
    started: Option<crate::Time>,
    retry: chrono::Duration,
    history: usize,
}

impl Service {
    pub fn new(unit: &str, version: &str, hub: Arc<dyn Hub>) -> Self {
        Self {
            unit: unit.to_owned(),
            version: version.to_owned(),
            hub,
            filters: Vec::new(),
            ways: Vec::new(),
            boot: None,
            host: way::host(),
            started: None,
            retry: chrono::Duration::seconds(30),
            history: 1024,
        }
    }

    /// The events and notes the unit reads, under the durable name of the unit.
    pub fn consume(mut self, filters: &[&str]) -> Self {
        self.filters = filters.iter().map(|f| (*f).to_owned()).collect();
        self
    }

    /// The unit's own ways, as its card lists them.
    pub fn ways(mut self, ways: &[&str]) -> Self {
        self.ways = ways.iter().map(|w| (*w).to_owned()).collect();
        self
    }

    /// The host's boot and name, in place of reading them.
    pub fn boot(mut self, boot: crate::Time, host: Option<&str>) -> Self {
        self.boot = Some(boot);
        self.host = host.map(str::to_owned);
        self
    }

    /// When the binary started, in place of [`started_at`].
    pub fn started(mut self, at: crate::Time) -> Self {
        self.started = Some(at);
        self
    }

    /// How long a stuck message waits before it is tried again, on the hub's clock; and
    /// an override left for another instance.
    pub fn retry(mut self, every: chrono::Duration) -> Self {
        self.retry = every;
        self
    }

    /// How many entries each list of [`Status`] keeps (1024).
    pub fn history(mut self, keep: usize) -> Self {
        self.history = keep;
        self
    }

    /// Take the requests, publish `up` and run until stopped or the hub's streams end.
    pub async fn start<U: Unit>(self, unit: U) -> Result<Running> {
        let ctx = Ctx {
            unit: self.unit.clone(),
            hub: self.hub.clone(),
        };
        let requests = self.hub.requests(&self.unit).await?;
        let messages = match self.filters.is_empty() {
            true => futures::stream::pending().boxed(),
            false => self.hub.consume(&self.unit, &self.filters).await?,
        };
        let boot = self
            .boot
            .or_else(way::boot)
            .ok_or_else(|| HubError::Invalid("cannot read when this host last started".into()))?;
        let up = Up {
            running_version: self.version.clone(),
            boot: utc_stamp(boot),
            host: self.host.clone(),
            running_commit: BUILD_COMMIT.map(str::to_owned),
            started_at: self
                .started
                .map_or_else(|| started_at().to_owned(), utc_stamp),
            id: new_id(),
            pid: std::process::id(),
        };
        let instance = up.id.clone();
        let body = serde_json::to_value(&up).expect("up is JSON");
        self.hub
            .publish(Draft::new(format!("evt.{}.up", self.unit), body))
            .await?;
        tracing::info!(unit = %self.unit, version = %self.version, "up");
        let (status, rx) = watch::channel(Status::default());
        let (stop, stopped) = oneshot::channel::<()>();
        let filters = self.filters.clone();
        let gate = Arc::new(Quiesce::default());
        let runner = Runner {
            ctx,
            unit: Arc::new(unit),
            version: self.version,
            ways: self.ways,
            retry: self.retry,
            history: self.history.max(1),
            instance,
            stuck: None,
            status,
            gate: gate.clone(),
        };
        let task = tokio::spawn(async move {
            let stop = async {
                // A dropped sender is no stop.
                if stopped.await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            until_stopped(&gate, runner.run(requests, messages), stop)
                .await
                .unwrap_or(Ok(()))
        });
        Ok(Running {
            filters,
            status: rx,
            stop: Some(stop),
            task,
        })
    }
}

/// A service that runs.
pub struct Running {
    filters: Vec<String>,
    status: watch::Receiver<Status>,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl Running {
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

    /// Stop between units of work: the running one finishes, no other starts.
    pub async fn stop(mut self) -> Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.join().await
    }

    /// Run until the service ends: a hub error, a stop, or the hub's streams closing.
    pub async fn join(self) -> Result<()> {
        self.task
            .await
            .unwrap_or_else(|e| Err(HubError::Invalid(format!("the service stopped: {e}"))))
    }
}

struct Stuck {
    delivery: Delivery,
    message: Message,
    why: String,
    /// When it is tried again, on the hub's clock.
    again: crate::Time,
}

/// `doc.<unit>.stuck.<id>`: the instance that holds a message it cannot get past, so
/// that another instance leaves its `skip` to it. The kit's own document.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Held {
    /// The `up` id of the instance.
    instance: String,
    why: String,
    /// It got past it, or set it aside.
    #[serde(default)]
    cleared: bool,
}

struct Runner<U> {
    ctx: Ctx,
    unit: Arc<U>,
    version: String,
    ways: Vec<String>,
    retry: chrono::Duration,
    history: usize,
    /// This instance: the id of its `up`.
    instance: String,
    stuck: Option<Stuck>,
    status: watch::Sender<Status>,
    gate: Arc<Quiesce>,
}

const LATE: &str = "late: received after its until";

/// The major version of the kit's own requests and events.
const V: u32 = 1;

impl<U: Unit> Runner<U> {
    async fn run(mut self, mut requests: Deliveries, mut messages: Deliveries) -> Result<()> {
        let clock = self.ctx.hub.clock();
        let gate = self.gate.clone();
        loop {
            let again = self.stuck.as_ref().map(|s| s.again);
            let retry = async {
                match again {
                    Some(t) => clock.until(t).await,
                    None => futures::future::pending().await,
                }
            };
            tokio::select! {
                r = requests.next() => match r {
                    Some(d) => {
                        let _unit = gate.unit().await;
                        self.request(d?).await?;
                    }
                    None => return Ok(()),
                },
                m = messages.next(), if self.stuck.is_none() => match m {
                    Some(d) => {
                        let _unit = gate.unit().await;
                        self.message(d?).await?;
                    }
                    None => return Ok(()),
                },
                () = retry => {
                    let _unit = gate.unit().await;
                    let Stuck { delivery, message, .. } = self.stuck.take().expect("stuck");
                    self.handle(delivery, message, true).await?;
                }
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

    async fn message(&mut self, d: Delivery) -> Result<()> {
        match d.message.clone() {
            Ok(m) => self.handle(d, m, false).await,
            Err(bad) => {
                tracing::warn!(unit = %self.ctx.unit, subject = %bad.subject, why = %bad.reason,
                    "a message the kit cannot read");
                let why = format!("its envelope: {}", bad.reason);
                self.note(|s| {
                    s.handled
                        .push((bad.place, String::new(), Handled::Refused(why)))
                });
                d.ack().await
            }
        }
    }

    /// One message; `again`, it was stuck before and is tried again.
    async fn handle(&mut self, d: Delivery, m: Message, again: bool) -> Result<()> {
        let handled = self.unit.handle(&self.ctx, &m).await;
        if let Handled::Stuck(why) = &handled {
            tracing::warn!(unit = %self.ctx.unit, id = %m.env.id, %why, "cannot get past a message");
            d.in_progress().await?;
            if !again {
                self.hold(&m.env.id, why, false).await?;
            }
            let stuck = (m.env.id.clone(), why.clone());
            self.note(|s| s.stuck = Some(stuck));
            self.stuck = Some(Stuck {
                delivery: d,
                message: m,
                why: why.clone(),
                again: self.ctx.hub.clock().now() + self.retry,
            });
            return Ok(());
        }
        if let Handled::Refused(why) = &handled {
            tracing::warn!(unit = %self.ctx.unit, id = %m.env.id, %why, "refused");
        }
        d.ack().await?;
        if again {
            self.hold(&m.env.id, "got past it", true).await?;
        }
        self.note(|s| {
            s.stuck = None;
            s.handled.push((m.place, m.env.id.clone(), handled));
        });
        Ok(())
    }

    fn held_name(&self, id: &str) -> Option<String> {
        is_id(id).then(|| format!("doc.{}.stuck.{id}", self.ctx.unit))
    }

    /// Write that this instance holds the message `id`, or that it is past it.
    async fn hold(&self, id: &str, why: &str, cleared: bool) -> Result<()> {
        let Some(name) = self.held_name(id) else {
            return Ok(());
        };
        let held = to_value(&Held {
            instance: self.instance.clone(),
            why: why.to_owned(),
            cleared,
        });
        let hub = &self.ctx.hub;
        loop {
            let written = match hub.doc_get(&name).await? {
                Some(doc) => hub.doc_update(&name, held.clone(), doc.revision).await,
                None => hub.doc_create(&name, held.clone()).await,
            };
            match written {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Another instance holds the message `id`, stuck: its `skip` is that instance's.
    async fn held_elsewhere(&self, id: &str) -> Result<bool> {
        if self.stuck.as_ref().is_some_and(|s| s.message.env.id == id) {
            return Ok(false);
        }
        let Some(name) = self.held_name(id) else {
            return Ok(false);
        };
        let held = self.ctx.hub.doc_get(&name).await?;
        let held = held.and_then(|d| serde_json::from_value::<Held>(d.value).ok());
        Ok(held.is_some_and(|h| !h.cleared && h.instance != self.instance))
    }

    async fn request(&mut self, d: Delivery) -> Result<()> {
        let m = match d.message.clone() {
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
        let name = m.env.kind.strip_prefix(&own).unwrap_or_default();
        let late = m.env.until.is_some_and(|t| t < self.ctx.hub.clock().now());
        // The kit's own by their exact subject and major version.
        let kit = matches!(name, "override" | "health");
        let reply = match name {
            _ if kit && m.env.v != V => Reply::refused(format!(
                "{} v{} is not read here: the kit reads v{V}",
                m.env.kind, m.env.v
            )),
            "override" => match self.override_(&m, late).await? {
                Some(reply) => reply,
                None => {
                    tracing::info!(unit = %self.ctx.unit, %id, "left for the instance that holds it");
                    self.note(|s| s.deferred.push(id));
                    let wait = self.retry.to_std().unwrap_or_default();
                    return d.nak(wait).await;
                }
            },
            _ if late => Reply::refused(LATE),
            "health" => {
                let checks = self.checks().await;
                Reply::value(way::health(&self.ctx.unit, &self.version, &checks))
            }
            _ => self.unit.request(&self.ctx, &m).await,
        }
        .with_reason();
        if m.env.reply.is_some() {
            self.ctx.hub.answer(&m, reply.body(&id)).await?;
        }
        self.note(|s| {
            s.answered.push(id);
            s.settled.push(m.place.clone());
        });
        d.ack().await
    }

    async fn checks(&self) -> Vec<Check> {
        let mut checks = vec![match &self.stuck {
            None => Check::ok("messages", "none stuck"),
            Some(s) => Check::fail(
                "messages",
                format!("cannot get past {}: {}", s.message.env.id, s.why),
                format!("mend it, or set it aside: override {} skip", self.ctx.unit),
            ),
        }];
        checks.extend(self.unit.checks(&self.ctx).await);
        checks
    }

    fn record_name(&self, id: &str) -> String {
        format!("doc.{}.override.{id}", self.ctx.unit)
    }

    fn claim_name(&self, id: &str) -> String {
        format!("doc.{}.override-claim.{id}", self.ctx.unit)
    }

    async fn read<T: serde::de::DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        let Some(doc) = self.ctx.hub.doc_get(name).await? else {
            return Ok(None);
        };
        serde_json::from_value(doc.value)
            .map(Some)
            .map_err(|e| HubError::Invalid(format!("{name}: {e}")))
    }

    /// `evt.<unit>.override`, from the record, under the id that the claim fixed:
    /// published once however often it is published again.
    async fn publish_record(&self, record: &Record, event: &str) -> Result<()> {
        let draft = Draft::new(format!("evt.{}.override", self.ctx.unit), to_value(record));
        self.ctx.hub.publish(draft.v(V).id(event)).await.map(drop)
    }

    /// Write the claim, or read the one that another instance wrote first.
    async fn claim(&self, name: &str, claim: Claim) -> Result<Claim> {
        match self.ctx.hub.doc_create(name, to_value(&claim)).await {
            Ok(_) => Ok(claim),
            Err(HubError::Conflict { .. }) => Ok(self.read(name).await?.unwrap_or(claim)),
            Err(e) => Err(e),
        }
    }

    /// One override, decided once for its id. Its first write is the claim: a refusal,
    /// for one late or no override, which is spent; or the claim to act, before the way
    /// runs. The record follows, written once, and the event is published from it, so
    /// the two never differ. Asked again under its id it answers what was decided, and
    /// one cut short after its claim is finished, also when it comes late. A way that is
    /// run again for the id finds its own write: `skip` and `unskip` by the request that
    /// the aside names, a unit's way by `req.env.id` in its own write. `None`: a `skip`
    /// of a message that another instance holds, left to that instance.
    async fn override_(&mut self, m: &Message, late: bool) -> Result<Option<Reply>> {
        // The envelope's id is checked as it is read: it is a key.
        let (name, claim_name) = (self.record_name(&m.env.id), self.claim_name(&m.env.id));
        // The kit's own documents; one that it cannot read is refused, and stops nothing.
        let unread = |e: HubError| match e {
            HubError::Invalid(why) => Ok(Reply::refused(format!("cannot read {why}"))),
            e => Err(e),
        };
        let claim: Option<Claim> = match self.read(&claim_name).await {
            Ok(c) => c,
            Err(e) => return unread(e).map(Some),
        };
        let record = match self.read::<Record>(&name).await {
            Ok(r) => r,
            Err(e) => return unread(e).map(Some),
        };
        if let Some(record) = record {
            let event = claim.map_or_else(|| record.request.clone(), |c| c.event);
            self.publish_record(&record, &event).await?;
            return Ok(Some(answer_of(&record).repeated()));
        }
        let refused = |c: &Claim| c.refusal.clone().map(|r| Reply::refused(r).repeated());
        if let Some(reply) = claim.as_ref().and_then(refused) {
            return Ok(Some(reply));
        }
        let ov = serde_json::from_value::<Override>(m.body.clone())
            .map_err(|e| e.to_string())
            .and_then(|ov| ov.check().map(|()| ov))
            .map_err(|why| format!("not an override: {why}"));
        let refusal = match (&claim, &ov) {
            (Some(_), _) => None,
            (None, _) if late => Some(LATE.to_owned()),
            (None, Err(why)) => Some(why.clone()),
            (None, Ok(_)) => None,
        };
        let fresh = Claim {
            request: m.env.id.clone(),
            by: m.env.sender.clone(),
            way: ov.as_ref().ok().map(|ov| ov.way.clone()),
            body: m.body.clone(),
            event: new_id(),
            refusal,
        };
        if fresh.refusal.is_some() {
            let mine = fresh.event.clone();
            let written = self.claim(&claim_name, fresh).await?;
            return Ok(match refused(&written) {
                Some(reply) if written.event == mine => Some(Reply {
                    repeated: false,
                    ..reply
                }),
                Some(reply) => Some(reply),
                // Another instance claimed it first, to act: its record answers.
                None => None,
            });
        }
        // One id names one override: asked again, it is the body that was claimed.
        if let Some(c) = &claim
            && c.body != m.body
        {
            return Ok(Some(Reply::refused(format!(
                "{} names another override",
                m.env.id
            ))));
        }
        let ov = match ov {
            Ok(ov) => ov,
            Err(why) => return Ok(Some(Reply::refused(why))),
        };
        if ov.way == SKIP
            && let Some(id) = &ov.item.id
            && self.held_elsewhere(id).await?
        {
            return Ok(None);
        }
        let claim = match claim {
            Some(claim) => claim,
            None => {
                let written = self.claim(&claim_name, fresh).await?;
                if let Some(reply) = refused(&written) {
                    return Ok(Some(reply));
                }
                if written.body != m.body {
                    return Ok(Some(Reply::refused(format!(
                        "{} names another override",
                        m.env.id
                    ))));
                }
                written
            }
        };
        let outcome = match ov.way.as_str() {
            SKIP => self.skip(&ov, &m.env.id).await?,
            UNSKIP => self.unskip(&ov, &m.env.id).await?,
            w if self.ways.iter().any(|own| own == w) => self.unit.way(&self.ctx, m, &ov).await,
            w => WayOutcome::Refused(format!("{w} is not a way of {}", self.ctx.unit)),
        };
        let (outcome, refusal, changed) = match outcome {
            WayOutcome::Done(changed) => (Outcome::Done, None, changed),
            WayOutcome::Refused(why) if why.is_empty() => {
                (Outcome::Refused, Some(NO_REASON.into()), Changed::default())
            }
            WayOutcome::Refused(why) => (Outcome::Refused, Some(why), Changed::default()),
        };
        let record = Record {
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
        let (record, repeated) = match self.ctx.hub.doc_create(&name, to_value(&record)).await {
            Ok(_) => (record, false),
            // Another instance recorded it first: answer what it did.
            Err(HubError::Conflict { .. }) => match self.read(&name).await? {
                Some(theirs) => (theirs, true),
                None => (record, false),
            },
            Err(e) => return Err(e),
        };
        self.publish_record(&record, &claim.event).await?;
        tracing::info!(unit = %self.ctx.unit, request = %record.request, way = %record.way,
            outcome = ?record.outcome, "override");
        let reply = answer_of(&record);
        Ok(Some(if repeated { reply.repeated() } else { reply }))
    }

    fn aside_name(&self, id: &str) -> String {
        format!("doc.{}.aside.{id}", self.ctx.unit)
    }

    async fn skip(&mut self, ov: &Override, request: &str) -> Result<WayOutcome> {
        let Some(id) = ov.item.id.clone().filter(|id| is_id(id)) else {
            return Ok(WayOutcome::Refused(
                "skip names the message by its id".into(),
            ));
        };
        let name = self.aside_name(&id);
        if self.stuck.as_ref().map(|s| s.message.env.id.as_str()) != Some(id.as_str()) {
            // This request set it aside already, and was cut short before its record.
            if let Some(doc) = self.ctx.hub.doc_get(&name).await?
                && let Ok(aside) = serde_json::from_value::<Aside>(doc.value)
                && aside.skip.as_deref() == Some(request)
                && aside.unskip.is_none()
            {
                return Ok(WayOutcome::Done(Changed {
                    aside: Some(id),
                    ..Changed::default()
                }));
            }
            return Ok(WayOutcome::Refused(format!(
                "{id} is not the message that {} cannot get past",
                self.ctx.unit
            )));
        }
        let stuck = self.stuck.take().expect("stuck");
        let aside = Aside {
            message: stuck.message.to_json(),
            place: stuck.message.place.clone(),
            skip: Some(request.to_owned()),
            unskip: None,
            extra: Default::default(),
        };
        let value = to_value(&aside);
        match self.ctx.hub.doc_get(&name).await? {
            // Set aside before and given again: this is a second time.
            Some(doc) => self.ctx.hub.doc_update(&name, value, doc.revision).await?,
            None => self.ctx.hub.doc_create(&name, value).await?,
        };
        // v2's dead letter: never given again, kept whole in the aside doc.
        stuck.delivery.term().await?;
        self.hold(&id, "set aside", true).await?;
        let place = stuck.message.place;
        self.note(|s| {
            s.stuck = None;
            s.handled
                .push((place, id.clone(), Handled::Refused("set aside".into())));
        });
        Ok(WayOutcome::Done(Changed {
            aside: Some(id),
            ..Changed::default()
        }))
    }

    async fn unskip(&mut self, ov: &Override, request: &str) -> Result<WayOutcome> {
        let Some(id) = ov.item.id.clone().filter(|id| is_id(id)) else {
            return Ok(WayOutcome::Refused(
                "unskip names the message by its id".into(),
            ));
        };
        let name = self.aside_name(&id);
        let Some(doc) = self.ctx.hub.doc_get(&name).await? else {
            return Ok(WayOutcome::Refused(format!("{id} is not set aside")));
        };
        let mut aside: Aside = match serde_json::from_value(doc.value.clone()) {
            Ok(a) => a,
            Err(e) => return Ok(WayOutcome::Refused(format!("{name}: {e}"))),
        };
        match aside.unskip.as_deref() {
            // This request gave it again, and was cut short before its record.
            Some(done) if done == request => {
                return Ok(WayOutcome::Done(Changed {
                    aside: Some(id),
                    ..Changed::default()
                }));
            }
            Some(_) => return Ok(WayOutcome::Refused(format!("{id} is not set aside"))),
            None => {}
        }
        let message = match aside.message() {
            Ok(m) => m,
            Err(e) => return Ok(WayOutcome::Refused(format!("{name}: {e}"))),
        };
        // The aside is owed until the unit has done the message's work.
        match self.unit.handle(&self.ctx, &message).await {
            Handled::Stuck(why) => Ok(WayOutcome::Refused(format!(
                "{} still cannot get past it: {why}",
                self.ctx.unit
            ))),
            Handled::Refused(why) => Ok(WayOutcome::Refused(format!(
                "{} refuses it, so it stays aside: {why}",
                self.ctx.unit
            ))),
            handled @ Handled::Done => {
                aside.unskip = Some(request.to_owned());
                self.ctx
                    .hub
                    .doc_update(&name, to_value(&aside), doc.revision)
                    .await?;
                let (place, mid) = (message.place, message.env.id);
                self.note(|s| s.handled.push((place, mid, handled)));
                Ok(WayOutcome::Done(Changed {
                    aside: Some(id),
                    ..Changed::default()
                }))
            }
        }
    }
}

fn answer_of(record: &Record) -> Reply {
    match record.outcome {
        Outcome::Refused => {
            Reply::refused(record.refusal.clone().unwrap_or_default()).with_reason()
        }
        Outcome::Done => Reply::done(),
    }
}

fn to_value<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).expect("a shape of the kit is JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
