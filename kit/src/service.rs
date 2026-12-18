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

/// What a running service has done, for a test to wait on.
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
    retry: chrono::Duration,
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
            retry: chrono::Duration::seconds(30),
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

    /// How long a stuck message waits before it is tried again, on the hub's clock.
    pub fn retry(mut self, every: chrono::Duration) -> Self {
        self.retry = every;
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
            started_at: started_at().to_owned(),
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
        let filters = self.filters.clone();
        let gate = Arc::new(Quiesce::default());
        let runner = Runner {
            ctx,
            unit: Arc::new(unit),
            version: self.version,
            ways: self.ways,
            retry: self.retry,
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

struct Runner<U> {
    ctx: Ctx,
    unit: Arc<U>,
    version: String,
    ways: Vec<String>,
    retry: chrono::Duration,
    stuck: Option<Stuck>,
    status: watch::Sender<Status>,
    gate: Arc<Quiesce>,
}

const LATE: &str = "late: received after its until";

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
                    self.handle(delivery, message).await?;
                }
            }
        }
    }

    async fn message(&mut self, d: Delivery) -> Result<()> {
        match d.message.clone() {
            Ok(m) => self.handle(d, m).await,
            Err(bad) => {
                tracing::warn!(unit = %self.ctx.unit, subject = %bad.subject, why = %bad.reason,
                    "a message the kit cannot read");
                let why = format!("its envelope: {}", bad.reason);
                self.status.send_modify(|s| {
                    s.handled
                        .push((bad.place, String::new(), Handled::Refused(why)))
                });
                d.ack().await
            }
        }
    }

    async fn handle(&mut self, d: Delivery, m: Message) -> Result<()> {
        let handled = self.unit.handle(&self.ctx, &m).await;
        if let Handled::Stuck(why) = &handled {
            tracing::warn!(unit = %self.ctx.unit, id = %m.env.id, %why, "cannot get past a message");
            d.in_progress().await?;
            let stuck = (m.env.id.clone(), why.clone());
            self.status.send_modify(|s| s.stuck = Some(stuck));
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
        self.status.send_modify(|s| {
            s.stuck = None;
            s.handled.push((m.place, m.env.id.clone(), handled));
        });
        Ok(())
    }

    async fn request(&mut self, d: Delivery) -> Result<()> {
        let m = match d.message.clone() {
            Ok(m) => m,
            Err(bad) => {
                tracing::warn!(unit = %self.ctx.unit, subject = %bad.subject, why = %bad.reason,
                    "a request the kit cannot read");
                self.status.send_modify(|s| s.unread.push(bad.place));
                return d.ack().await;
            }
        };
        let id = m.env.id.clone();
        let own = format!("req.{}.", self.ctx.unit);
        let name = m.env.kind.strip_prefix(&own).unwrap_or_default();
        let late = m.env.until.is_some_and(|t| t < self.ctx.hub.clock().now());
        let reply = match name {
            "override" => self.override_(&m, late).await?,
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
        self.status.send_modify(|s| s.answered.push(id));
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

    async fn recorded(&self, name: &str) -> Result<Option<Record>> {
        let Some(doc) = self.ctx.hub.doc_get(name).await? else {
            return Ok(None);
        };
        serde_json::from_value(doc.value)
            .map(Some)
            .map_err(|e| HubError::Invalid(format!("{name}: {e}")))
    }

    /// `evt.<unit>.override`, from the record and under the request's id: published once
    /// however often it is published again.
    async fn publish_record(&self, record: &Record) -> Result<()> {
        let event = Draft::new(format!("evt.{}.override", self.ctx.unit), to_value(record));
        self.ctx
            .hub
            .publish(event.id(record.request.clone()))
            .await
            .map(drop)
    }

    /// One override, recorded once for its id. Its first write is the claim, before the
    /// way runs; the record follows, written once, and the event is published from the
    /// record, so the two never differ. Asked again under its id it answers what was
    /// done, and one cut short after its claim is finished, also when it comes late. A
    /// way that is run again for the id finds its own write: `skip` and `unskip` by the
    /// request that the aside names, a unit's way by `req.env.id` in its own write.
    async fn override_(&mut self, m: &Message, late: bool) -> Result<Reply> {
        // The envelope's id is checked as it is read: it is a key.
        let (name, claim) = (self.record_name(&m.env.id), self.claim_name(&m.env.id));
        if let Some(record) = self.recorded(&name).await? {
            self.publish_record(&record).await?;
            return Ok(answer_of(&record).repeated());
        }
        let claimed = self.ctx.hub.doc_get(&claim).await?.is_some();
        if late && !claimed {
            return Ok(Reply::refused(LATE));
        }
        let ov: Override = match serde_json::from_value(m.body.clone()) {
            Ok(ov) => ov,
            Err(e) => return Ok(Reply::refused(format!("not an override: {e}"))),
        };
        if let Err(why) = ov.check() {
            return Ok(Reply::refused(format!("not an override: {why}")));
        }
        if !claimed {
            let value = to_value(&Claim {
                request: m.env.id.clone(),
                by: m.env.sender.clone(),
                way: ov.way.clone(),
            });
            match self.ctx.hub.doc_create(&claim, value).await {
                // Another instance claimed it first. Each way is keyed by the request id,
                // and the record below is written once.
                Ok(_) | Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e),
            }
        }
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
            Err(HubError::Conflict { .. }) => match self.recorded(&name).await? {
                Some(theirs) => (theirs, true),
                None => (record, false),
            },
            Err(e) => return Err(e),
        };
        self.publish_record(&record).await?;
        tracing::info!(unit = %self.ctx.unit, request = %record.request, way = %record.way,
            outcome = ?record.outcome, "override");
        let reply = answer_of(&record);
        Ok(if repeated { reply.repeated() } else { reply })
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
        let place = stuck.message.place;
        self.status.send_modify(|s| {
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
        match self.unit.handle(&self.ctx, &message).await {
            Handled::Stuck(why) => Ok(WayOutcome::Refused(format!(
                "{} still cannot get past it: {why}",
                self.ctx.unit
            ))),
            handled => {
                aside.unskip = Some(request.to_owned());
                self.ctx
                    .hub
                    .doc_update(&name, to_value(&aside), doc.revision)
                    .await?;
                let (place, mid) = (message.place, message.env.id);
                self.status
                    .send_modify(|s| s.handled.push((place, mid, handled)));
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
