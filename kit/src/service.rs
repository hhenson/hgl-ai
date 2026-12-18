//! Runs a unit that is a service: connect, `evt.<unit>.up`, `req.<unit>.health` and
//! `req.<unit>.override` with the unit's own ways and the two that every service has
//! (`skip`, `unskip`). Keeps `doc.<unit>.aside.<id>`, publishes `evt.<unit>.override`
//! and acts once for a request id.
//!
//! A message that the unit cannot get past stays where it is and is tried again on the
//! hub's clock, so nothing behind it is lost; `skip` sets it aside and the unit goes on.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::hub::{Deliveries, Delivery, Draft, Hub, HubError, Message, Place, Result};
use crate::log::Log;
use crate::way::{self, Aside, Check, Outcome, Override, Record, Reply, SKIP, UNSKIP, WayOutcome};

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
    pub log: Log,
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

    /// One of the unit's own ways out, as its card lists them. It may run twice for one
    /// request id.
    async fn way(&self, _ctx: &Ctx, ov: &Override) -> WayOutcome {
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
}

/// A service, before it starts.
pub struct Service {
    unit: String,
    version: String,
    hub: Arc<dyn Hub>,
    filters: Vec<String>,
    ways: Vec<String>,
    boot: Option<String>,
    retry: chrono::Duration,
    log: Option<Log>,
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
            retry: chrono::Duration::seconds(30),
            log: None,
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

    /// The host's boot, in place of reading it.
    pub fn boot(mut self, boot: &str) -> Self {
        self.boot = Some(boot.to_owned());
        self
    }

    /// How long a stuck message waits before it is tried again, on the hub's clock.
    pub fn retry(mut self, every: chrono::Duration) -> Self {
        self.retry = every;
        self
    }

    pub fn log(mut self, log: Log) -> Self {
        self.log = Some(log);
        self
    }

    /// Take the requests, publish `up` and run until the hub's streams end.
    pub async fn start<U: Unit>(self, unit: U) -> Result<Running> {
        let log = self
            .log
            .clone()
            .unwrap_or_else(|| Log::new(&self.unit, self.hub.clock()));
        let ctx = Ctx {
            unit: self.unit.clone(),
            hub: self.hub.clone(),
            log,
        };
        let requests = self.hub.requests(&self.unit).await?;
        let messages = match self.filters.is_empty() {
            true => futures::stream::pending().boxed(),
            false => self.hub.consume(&self.unit, &self.filters).await?,
        };
        let boot = self.boot.clone().unwrap_or_else(way::boot);
        self.hub
            .publish(Draft::new(
                format!("evt.{}.up", self.unit),
                way::up(&self.version, &boot),
            ))
            .await?;
        ctx.log.info("up", &[("version", json!(self.version))]);
        let (status, rx) = watch::channel(Status::default());
        let filters = self.filters.clone();
        let runner = Runner {
            ctx,
            unit: Arc::new(unit),
            version: self.version,
            ways: self.ways,
            retry: self.retry,
            stuck: None,
            status,
        };
        let task = tokio::spawn(runner.run(requests, messages));
        Ok(Running {
            filters,
            status: rx,
            task,
        })
    }
}

/// A service that runs.
pub struct Running {
    filters: Vec<String>,
    status: watch::Receiver<Status>,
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

    pub fn stop(self) {
        self.task.abort();
    }

    /// Run until the service ends: a hub error, or the hub's streams closing.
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
}

impl<U: Unit> Runner<U> {
    async fn run(mut self, mut requests: Deliveries, mut messages: Deliveries) -> Result<()> {
        let clock = self.ctx.hub.clock();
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
                    Some(d) => self.request(d?).await?,
                    None => return Ok(()),
                },
                m = messages.next(), if self.stuck.is_none() => match m {
                    Some(d) => self.message(d?).await?,
                    None => return Ok(()),
                },
                () = retry => {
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
                self.ctx.log.warn(
                    "a message the kit cannot read",
                    &[("subject", json!(bad.subject)), ("why", json!(bad.reason))],
                );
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
            self.ctx.log.warn(
                "cannot get past a message",
                &[("id", json!(m.env.id)), ("why", json!(why))],
            );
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
            self.ctx
                .log
                .warn("refused", &[("id", json!(m.env.id)), ("why", json!(why))]);
        }
        d.ack().await?;
        self.status.send_modify(|s| {
            s.stuck = None;
            s.handled.push((m.place, m.env.id.clone(), handled));
        });
        Ok(())
    }

    async fn request(&mut self, d: Delivery) -> Result<()> {
        let Ok(m) = d.message.clone() else {
            self.ctx.log.warn("a request the kit cannot read", &[]);
            return d.ack().await;
        };
        let id = m.env.id.clone();
        let name = m.env.kind.rsplit('.').next().unwrap_or_default().to_owned();
        let late = m.env.until.is_some_and(|t| t < self.ctx.hub.clock().now());
        let reply = if name == "override" {
            self.override_(&m, late).await?
        } else if late {
            Some(Reply::refused("late: received after its until"))
        } else if name == "health" {
            Some(Reply::Value(way::health(
                &self.version,
                &self.checks().await,
            )))
        } else {
            Some(self.unit.request(&self.ctx, &m).await)
        };
        if let Some(reply) = reply {
            if m.env.reply.is_some() {
                self.ctx.hub.answer(&m, reply.body(&id)).await?;
            }
            self.status.send_modify(|s| s.answered.push(id));
        }
        d.ack().await
    }

    async fn checks(&self) -> Vec<Check> {
        let mut checks = vec![match &self.stuck {
            None => Check::ok("messages"),
            Some(s) => Check::failed(
                "messages",
                format!("cannot get past {}: {}", s.message.env.id, s.why),
            ),
        }];
        checks.extend(self.unit.checks(&self.ctx).await);
        checks
    }

    fn record_name(&self, id: &str) -> String {
        format!("doc.{}.override.{id}", self.ctx.unit)
    }

    /// One override, acted on once for its id. `None`: another instance has it.
    async fn override_(&mut self, m: &Message, late: bool) -> Result<Option<Reply>> {
        let hub = self.ctx.hub.clone();
        let name = self.record_name(&m.env.id);
        // Asked again: answer what was done.
        let existing = hub.doc_get(&name).await?;
        if let Some(doc) = &existing {
            let record: Record = serde_json::from_value(doc.value.clone())
                .map_err(|e| HubError::Invalid(format!("{name}: {e}")))?;
            if record.outcome != Outcome::Working {
                return Ok(Some(answer_of(&record)));
            }
        } else if late {
            // Judged before the first write: one whose first write is made is finished.
            return Ok(Some(Reply::refused("late: received after its until")));
        }
        let ov: Override = match serde_json::from_value(m.body.clone()) {
            Ok(ov) => ov,
            Err(e) => return Ok(Some(Reply::refused(format!("not an override: {e}")))),
        };
        let mut record = Record {
            request: m.env.id.clone(),
            by: m.env.sender.clone(),
            way: ov.way.clone(),
            item: ov.item.clone(),
            reason: ov.reason.clone(),
            thread: ov.thread.clone(),
            outcome: Outcome::Working,
            why: None,
            changed: Value::Null,
            extra: Default::default(),
        };
        // The first write names the request, so two instances cannot both make it.
        let revision = match existing {
            Some(doc) => doc.revision,
            None => match hub.doc_create(&name, to_value(&record)).await {
                Ok(r) => r,
                Err(HubError::Conflict { .. }) => return Ok(None),
                Err(e) => return Err(e),
            },
        };
        let outcome = match ov.way.as_str() {
            SKIP => self.skip(&ov, &m.env.id).await?,
            UNSKIP => self.unskip(&ov, &m.env.id).await?,
            w if self.ways.iter().any(|own| own == w) => self.unit.way(&self.ctx, &ov).await,
            w => WayOutcome::Refused(format!("{w} is not a way of {}", self.ctx.unit)),
        };
        match outcome {
            WayOutcome::Done { changed } => {
                record.outcome = Outcome::Done;
                record.changed = changed;
            }
            WayOutcome::Refused(why) => {
                record.outcome = Outcome::Refused;
                record.why = Some(why);
            }
        }
        hub.publish(
            Draft::new(format!("evt.{}.override", self.ctx.unit), to_value(&record))
                .id(m.env.id.clone()),
        )
        .await?;
        hub.doc_put(&name, to_value(&record), revision).await?;
        self.ctx.log.info(
            "override",
            &[
                ("request", json!(record.request)),
                ("way", json!(record.way)),
                ("item", json!(record.item)),
                ("outcome", json!(record.outcome)),
            ],
        );
        Ok(Some(answer_of(&record)))
    }

    fn aside_name(&self, id: &str) -> String {
        format!("doc.{}.aside.{id}", self.ctx.unit)
    }

    async fn skip(&mut self, ov: &Override, request: &str) -> Result<WayOutcome> {
        let name = self.aside_name(&ov.item);
        if self.stuck.as_ref().map(|s| s.message.env.id.as_str()) != Some(ov.item.as_str()) {
            // Run twice for one request: the message is already aside.
            if let Some(doc) = self.ctx.hub.doc_get(&name).await?
                && doc.value.get("skip").and_then(Value::as_str) == Some(request)
            {
                return Ok(WayOutcome::Done {
                    changed: json!({ "aside": name }),
                });
            }
            return Ok(WayOutcome::Refused(format!(
                "{} is not the message that {} cannot get past",
                ov.item, self.ctx.unit
            )));
        }
        let stuck = self.stuck.take().expect("stuck");
        let aside = Aside {
            message: stuck.message.to_json(),
            subject: stuck.delivery.subject.clone(),
            place: stuck.message.place,
            stuck: stuck.why.clone(),
            skip: request.to_owned(),
            unskip: None,
            extra: Default::default(),
        };
        let value = to_value(&aside);
        match self.ctx.hub.doc_get(&name).await? {
            // Set aside before and given again: this is a second time.
            Some(doc) => self.ctx.hub.doc_put(&name, value, doc.revision).await?,
            None => self.ctx.hub.doc_create(&name, value).await?,
        };
        stuck.delivery.ack().await?;
        let place = stuck.message.place;
        let id = stuck.message.env.id.clone();
        self.status.send_modify(|s| {
            s.stuck = None;
            s.handled
                .push((place, id, Handled::Refused("set aside".into())));
        });
        Ok(WayOutcome::Done {
            changed: json!({ "aside": name, "control": "the message stopped the unit" }),
        })
    }

    async fn unskip(&mut self, ov: &Override, request: &str) -> Result<WayOutcome> {
        let name = self.aside_name(&ov.item);
        let Some(doc) = self.ctx.hub.doc_get(&name).await? else {
            return Ok(WayOutcome::Refused(format!("{} is not set aside", ov.item)));
        };
        let mut aside: Aside = match serde_json::from_value(doc.value.clone()) {
            Ok(a) => a,
            Err(e) => return Ok(WayOutcome::Refused(format!("{name}: {e}"))),
        };
        match aside.unskip.as_deref() {
            Some(r) if r == request => {
                return Ok(WayOutcome::Done {
                    changed: json!({ "given": name }),
                });
            }
            Some(_) => return Ok(WayOutcome::Refused(format!("{} is not set aside", ov.item))),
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
                    .doc_put(&name, to_value(&aside), doc.revision)
                    .await?;
                let (place, id) = (message.place, message.env.id.clone());
                self.status
                    .send_modify(|s| s.handled.push((place, id, handled)));
                Ok(WayOutcome::Done {
                    changed: json!({ "given": name, "place": place }),
                })
            }
        }
    }
}

fn answer_of(record: &Record) -> Reply {
    match record.outcome {
        Outcome::Refused => Reply::Refused(record.why.clone().unwrap_or_default()),
        _ => Reply::Value(to_value(record)),
    }
}

fn to_value<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).expect("a shape of the kit is JSON")
}
