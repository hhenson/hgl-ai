//! The service: v2's fold loop (`crates/console/src/service.rs`, `fold_batch`), with the
//! owner's input as a request.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use hgl_ai_kit::{
    Changed, Check, Ctx, Handled, Hub, HubError, Message, Override, Reply, Running, Service, Unit,
    WayOutcome, clock::utc_stamp, hub,
};
use serde_json::{json, to_value};

use crate::{
    event::{Body, Event, Sender},
    schema,
    settings::Live,
    store::{self, ANSWER, Error, Outcome, SAID},
    way::CLOSE,
};

const QUESTION: &str = "evt.roles.question";
/// What became of a note, the unit's own among them.
const NOTE: &str = "evt.bridge.note";
/// A change of the rules, which can name the thread that it comes from.
const RULES_CHANGED: &str = "evt.rules.changed";
const READ: [&str; 5] = [QUESTION, ANSWER, SAID, NOTE, RULES_CHANGED];
const INPUT: &str = "req.owner.answer";

struct Owner {
    live: Arc<Live>,
    /// An input may be between its steps: [`store::resume`] before anything else.
    unfinished: AtomicBool,
}

pub async fn start(hub: Arc<dyn Hub>, live: Arc<Live>) -> hub::Result<Running> {
    let ready = async {
        store::resume(hub.as_ref(), &live.refresh().limits()).await?;
        store::find_projects(hub.as_ref()).await
    };
    match ready.await {
        Ok(()) => {}
        Err(Error::Hub(e)) => return Err(e),
        Err(Error::Refused(why)) => return Err(HubError::Invalid(why.0)),
    }
    let unit = Owner {
        live,
        unfinished: AtomicBool::new(false),
    };
    // Its own events too: each is sent to its seat as a note, and tried again until it is.
    Service::new("owner", env!("CARGO_PKG_VERSION"), hub)
        .consume(&READ)
        .ways(&[CLOSE])
        .start(unit)
        .await
}

impl Owner {
    async fn resume(&self, hub: &dyn Hub) -> store::Result<()> {
        if self.unfinished.load(Ordering::Relaxed) {
            store::resume(hub, &self.live.refresh().limits()).await?;
            self.unfinished.store(false, Ordering::Relaxed);
        }
        Ok(())
    }
}

#[async_trait]
impl Unit for Owner {
    async fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        let hub = ctx.hub.as_ref();
        let resumed = self.resume(hub).await;
        let waiting = store::pending(hub).await;
        let inputs = match (resumed, waiting) {
            (Ok(()), Ok(names)) if names.is_empty() => Check::ok(
                "inputs",
                "every input of the owner is recorded and published",
            ),
            (Ok(()), Ok(names)) => Check::warn(
                "inputs",
                format!("{} not finished: {}", names.len(), names.join(", ")),
                "restart the owner unit, which goes on with them",
            ),
            (Err(e), _) | (_, Err(e)) => Check::warn(
                "inputs",
                format!("not finished: {e}"),
                "ask for health again once the hub answers",
            ),
        };
        let seat = match store::conversation_seat(hub, None).await {
            Ok(seat) => Check::ok(
                "controller",
                format!("a conversation goes to {}", seat.written()),
            ),
            Err(e) => Check::warn("controller", e.to_string(), "see hgl-ai rules show"),
        };
        vec![self.live.check(), inputs, seat]
    }

    async fn handle(&self, ctx: &Ctx, msg: &Message) -> Handled {
        let kind = msg.env.kind.as_str();
        if !READ.contains(&kind) {
            return Handled::Refused(format!("{kind} is not read here"));
        }
        if msg.env.v != 1 || !schema::accepts(&format!("{kind}.v1"), &msg.body) {
            return Handled::Refused(format!("not {kind}.v1"));
        }
        let hub = ctx.hub.as_ref();
        if let Err(e) = self.resume(hub).await {
            return Handled::Stuck(e.to_string());
        }
        let limits = self.live.refresh().limits();
        let done = match kind {
            QUESTION => store::question(hub, msg, &limits).await,
            NOTE => store::ended(hub, msg).await,
            RULES_CHANGED => store::rules_changed(hub, msg, &limits).await,
            _ => store::deliver(hub, msg, &limits).await,
        };
        match done {
            Ok(()) => Handled::Done,
            Err(Error::Refused(why)) => Handled::Refused(why.0),
            Err(Error::Hub(e)) => Handled::Stuck(e.to_string()),
        }
    }

    async fn request(&self, ctx: &Ctx, msg: &Message) -> Reply {
        if msg.env.kind != INPUT
            || msg.env.v != 1
            || !schema::accepts("req.owner.answer.v1", &msg.body)
        {
            return Reply::refused(format!("not {INPUT}.v1"));
        }
        let hub = ctx.hub.as_ref();
        let again = "ask again under the same id";
        if let Err(e) = self.resume(hub).await {
            return Reply::refused(format!("the hub does not answer, {again}: {e}"));
        }
        match store::take(hub, msg, &self.live.refresh().limits()).await {
            Ok(Outcome::Taken(taken)) => {
                let mut value = json!({ "id": taken.thread });
                if let Some(decision) = taken.decision {
                    value["decision"] = json!(decision);
                }
                let reply = Reply::value(value);
                if taken.repeated {
                    reply.repeated()
                } else {
                    reply
                }
            }
            Ok(Outcome::Unfinished(e)) => {
                tracing::warn!(request = msg.env.id, "an input is not finished: {e}");
                self.unfinished.store(true, Ordering::Relaxed);
                Reply::accepted()
            }
            Err(Error::Refused(why)) => Reply::refused(why.0),
            Err(Error::Hub(e)) => {
                // The input's own first write may have reached the hub.
                self.unfinished.store(true, Ordering::Relaxed);
                Reply::refused(format!("the hub did not confirm it, {again}: {e}"))
            }
        }
    }

    /// `close THREAD`: closed with no answer. It states no word of the owner.
    async fn way(&self, ctx: &Ctx, req: &Message, ov: &Override) -> WayOutcome {
        if ov.way != CLOSE {
            return WayOutcome::Refused(format!("{} is not a way of this unit", ov.way));
        }
        let ev = Event {
            thread: ov.item.id.clone().unwrap_or_default(),
            id: req.env.id.clone(),
            sender: Sender::Operator,
            at: utc_stamp(req.env.time),
            seq: None,
            body: Body::Closed {
                reason: ov.reason.clone(),
            },
        };
        let limits = self.live.refresh().limits();
        match store::record(ctx.hub.as_ref(), &ev, &limits).await {
            Ok(r) => WayOutcome::Done(Changed {
                before: r.before,
                after: to_value(&r.after).ok(),
                revision: Some(r.revision.0),
                ..Changed::default()
            }),
            Err(e) => WayOutcome::Refused(e.to_string()),
        }
    }
}
