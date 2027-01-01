//! The service: v2's fold loop (`crates/console/src/service.rs`, `fold_batch`), with the
//! owner's input as a request.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use async_trait::async_trait;
use hgl_ai_kit::{
    Changed, Check, Ctx, Handled, Hub, HubError, Message, Override, Reply, Running, Service, Time,
    Unit, WayOutcome, clock::utc_stamp, hub,
};
use serde_json::json;

use crate::{
    ask::{LANDED, NOT_LANDED, ROLLED, ROLLED_BACK},
    event::{Body, Event, Sender},
    find,
    gate::{self, Work},
    import,
    index::{Index, Noted},
    model::OPERATOR,
    over::Over,
    schema,
    settings::Live,
    store::{self, ANSWER, Error, Outcome, RELEASE_QUESTION, SAID, Taken},
    way::{CLOSE, close},
};

const QUESTION: &str = "evt.roles.question";
/// What became of a note, the unit's own among them.
const NOTE: &str = "evt.bridge.note";
/// A change of the rules, which can name the thread that it comes from.
const RULES_CHANGED: &str = "evt.rules.changed";
/// What the deputy wants done.
const PROPOSED: &str = "evt.roles.proposed";
const READ: [&str; 11] = [
    QUESTION,
    RELEASE_QUESTION,
    ANSWER,
    SAID,
    NOTE,
    RULES_CHANGED,
    PROPOSED,
    LANDED,
    NOT_LANDED,
    ROLLED,
    ROLLED_BACK,
];
const INPUT: &str = "req.owner.answer";
const FIND: &str = "req.owner.find";
const IMPORT: &str = "req.owner.import";

struct Owner {
    live: Arc<Live>,
    /// An input may be between its steps: [`store::resume`] before anything else.
    unfinished: AtomicBool,
    index: Arc<Index>,
    work: Arc<Work>,
    /// They end with the service.
    _threads: Following,
    _days: Following,
    _acts: Following,
    _cards: Following,
    _left: Following,
}

/// The reply to what is recorded.
fn done(taken: Taken) -> Reply {
    let mut value = json!({ "id": taken.thread });
    if let Some(decision) = taken.decision {
        value["decision"] = json!(decision);
    }
    let reply = Reply::value(value);
    match taken.repeated {
        true => reply.repeated(),
        false => reply,
    }
}

/// The unit cannot get past the message `id`. The kit's check gives the text, and does not name
/// the command.
fn stuck(id: &str, e: &HubError) -> Handled {
    Handled::Stuck(match e {
        HubError::Unreachable { .. } => e.to_string(),
        _ => format!(
            "{e}. Where that cannot be mended, `hgl-ai thread override skip {id} --reason TEXT` \
             sets the message aside"
        ),
    })
}

/// From `at` on, and again `act_wait_seconds` after each look, go on with what another instance of
/// the unit left as it ended: an input that it had taken off the hub, an act on its way, a count of the
/// cards. Each step is done once, so it does no harm where that one is still at it.
async fn take_over(hub: &dyn Hub, live: &Live, index: &Arc<Index>, work: &Work, mut at: Time) {
    let hub = &Noted::over(hub, index);
    let clock = hub.clock();
    loop {
        clock.until(at).await;
        let tuning = live.effective(hub).await;
        let done = store::resume(hub, &tuning.limits(), live.console().as_deref()).await;
        if let Err(e) = done {
            tracing::warn!("an input is not finished: {e}");
        }
        work.wake();
        index.acts.wake();
        at = clock.now() + tuning.act_wait();
    }
}

/// A task beside the service: the one that reads every thread after the start, the one that
/// follows the lines of the day, the one that sends the acts, the one that counts their cards, and the one that takes over what is left.
struct Following(tokio::task::JoinHandle<()>);

impl Drop for Following {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub async fn start(hub: Arc<dyn Hub>, live: Arc<Live>) -> hub::Result<Running> {
    let index = Arc::new(Index::new(hub.clock().now()));
    let limits = live.effective(hub.as_ref()).await.limits();
    let resumed = {
        let hub = &Noted::over(hub.as_ref(), &index);
        store::resume(hub, &limits, live.console().as_deref()).await
    };
    let unfinished = match resumed {
        Ok(()) => false,
        // One late answer does not end the start: the next message or look goes on with them.
        Err(Error::Hub(e @ HubError::Unreachable { .. })) => {
            tracing::warn!("an input is not finished: {e}");
            true
        }
        Err(Error::Hub(e)) => return Err(e),
        Err(Error::Refused(why)) => return Err(HubError::Invalid(why.0)),
    };
    // All but a search goes on without them.
    let threads = {
        let (hub, live, index) = (hub.clone(), live.clone(), index.clone());
        tokio::spawn(async move {
            let hub = &Noted::over(hub.as_ref(), &index);
            index.read_threads(hub, &live).await;
        })
    };
    let days = {
        let (hub, live, index) = (hub.clone(), live.clone(), index.clone());
        tokio::spawn(async move { index.follow_days(hub.as_ref(), &live).await })
    };
    let work = Arc::new(Work::default());
    let acts = {
        let (hub, live, index, work) = (hub.clone(), live.clone(), index.clone(), work.clone());
        tokio::spawn(async move { work.run(hub.as_ref(), &live, &index).await })
    };
    let cards = {
        let (hub, live, index) = (hub.clone(), live.clone(), index.clone());
        tokio::spawn(async move { index.acts.run(hub.as_ref(), &live).await })
    };
    let left = {
        let (hub, live, index, work) = (hub.clone(), live.clone(), index.clone(), work.clone());
        let wait = live.effective(hub.as_ref()).await.act_wait();
        let at = hub.clock().now() + wait;
        tokio::spawn(async move { take_over(hub.as_ref(), &live, &index, &work, at).await })
    };
    let unit = Owner {
        live,
        unfinished: AtomicBool::new(unfinished),
        index,
        work,
        _threads: Following(threads),
        _days: Following(days),
        _acts: Following(acts),
        _cards: Following(cards),
        _left: Following(left),
    };
    // Its own events too: each is sent to its seat as a note, and tried again until it is.
    Service::new("owner", env!("CARGO_PKG_VERSION"), hub)
        .consume(&READ)
        .ways(&[CLOSE])
        // It can wait for the texts after a start, and holds up nothing else meanwhile.
        .read_only(&["find"])
        .start(unit)
        .await
}

impl Owner {
    fn noted<'a>(&'a self, ctx: &'a Ctx) -> Over<Noted<'a>> {
        Noted::over(ctx.hub.as_ref(), &self.index)
    }

    async fn resume(&self, hub: &dyn Hub) -> store::Result<()> {
        if self.unfinished.load(Ordering::Relaxed) {
            let limits = self.live.effective(hub).await.limits();
            let done = store::resume(hub, &limits, self.live.console().as_deref()).await;
            // A tap among them has put its act on its way, also where a later input failed.
            self.work.wake();
            done?;
            self.unfinished.store(false, Ordering::Relaxed);
        }
        Ok(())
    }

    /// An old thread or decision. It is known by what it wrote, so it is asked again as it is.
    async fn import(&self, hub: &dyn Hub, msg: &Message) -> Reply {
        if msg.env.sender != OPERATOR {
            return Reply::refused("only the operator brings in what is old");
        }
        if !self.index.is_whole() {
            return Reply::refused(
                "the threads are still being read after a start, bring it in again in a while",
            );
        }
        let limits = self.live.effective(hub).await.limits();
        let done = async {
            // The texts say which thread has a decision.
            self.index.refresh(hub).await?;
            let has = |id: &str| self.index.held().decided_in(id);
            import::take(hub, &msg.body, has, &limits).await
        };
        match done.await {
            Ok(taken) => self::done(taken),
            Err(Error::Refused(why)) => Reply::refused(why.0),
            Err(Error::Hub(e)) => Reply::refused(format!(
                "the hub did not confirm it, bring it in again: {e}"
            )),
        }
    }

    /// Answered from memory. The hub is asked only for the threads that were written since the
    /// last search. After a start it waits until every thread is read, and no longer than its asker.
    async fn find(&self, hub: &dyn Hub, msg: &Message) -> Reply {
        let began = Instant::now();
        let was_whole = self.index.is_whole();
        let over = async {
            match msg.env.until {
                Some(until) => hub.clock().until(until).await,
                None => std::future::pending().await,
            }
        };
        let read = tokio::select! {
            biased;
            read = self.index.ready(hub) => read,
            () = over => {
                let why = self.index.late().map(|why| format!(": {why}"));
                return Reply::refused(format!(
                    "the threads were not read in time, ask again in a while{}",
                    why.unwrap_or_default()
                ));
            }
        };
        let reply = match read {
            Ok(()) => {
                let bounds = self.live.effective(hub).await.found();
                find::find(&self.index.held(), &self.index.boot, &msg.body, &bounds)
                    .map_or_else(|why| Reply::refused(why.0), Reply::value)
            }
            Err(e) => Reply::refused(format!("a changed thread cannot be read, ask again: {e}")),
        };
        // The wait for the first read says nothing of how long a search takes.
        if was_whole {
            self.index.took(began.elapsed());
        }
        reply
    }
}

#[async_trait]
impl Unit for Owner {
    async fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        let hub = &self.noted(ctx);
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
                format!(
                    "restart the owner unit, which goes on with them. Where one stays, say it \
                     again, or end its thread: {}",
                    close("THREAD")
                ),
            ),
            (Err(e), _) | (_, Err(e)) => Check::warn(
                "inputs",
                format!("not finished: {e}"),
                "ask for health again once the hub answers",
            ),
        };
        let seat = match store::conversation_seat(hub, None).await {
            Ok((seat, _)) => Check::ok(
                "controller",
                format!("a conversation goes to {}", seat.written()),
            ),
            Err(e) => Check::warn(
                "controller",
                e.to_string(),
                "see hgl-ai rules show; the owner or the operator corrects them with \
                 `hgl-ai rules set seat JSON --reason TEXT`",
            ),
        };
        // What was mended since is not told of any more.
        let read = match self.index.is_whole() {
            true => self.index.refresh(hub).await,
            // The task beside the service is at it, and the check says so.
            false => Ok(()),
        };
        let (tuning, settings) = self.live.check_effective(hub).await;
        let [search, mut texts] = self.index.checks(tuning.slow());
        if let Err(e) = read {
            texts = Check::warn(
                "texts",
                format!("a changed thread cannot be read: {e}"),
                "ask for health again once the hub answers",
            );
        }
        let acts = self.work.check(hub).await;
        let cards = self.index.acts.check();
        vec![settings, inputs, seat, acts, cards, search, texts]
    }

    async fn handle(&self, ctx: &Ctx, msg: &Message) -> Handled {
        let kind = msg.env.kind.as_str();
        if !READ.contains(&kind) {
            return Handled::Refused(format!("{kind} is not read here"));
        }
        if msg.env.v != 1 || !schema::accepts(&format!("{kind}.v1"), &msg.body) {
            return Handled::Refused(format!("not {kind}.v1"));
        }
        if kind == RULES_CHANGED {
            self.index.acts.wake();
        }
        let hub = &self.noted(ctx);
        if let Err(e) = self.resume(hub).await {
            return Handled::Stuck(e.to_string());
        }
        let limits = self.live.effective(hub).await.limits();
        let done = match kind {
            QUESTION | RELEASE_QUESTION => store::question(hub, msg, &limits).await,
            NOTE => store::ended(hub, msg).await,
            RULES_CHANGED => store::rules_changed(hub, msg, &limits).await,
            LANDED | NOT_LANDED | ROLLED | ROLLED_BACK => {
                let done = gate::came(hub, msg, &limits).await;
                // One that has its end now is no longer late.
                self.work.wake();
                done
            }
            PROPOSED => {
                let (console, forge) = (self.live.console(), self.live.forge());
                let (console, forge) = (console.as_deref(), forge.as_deref());
                let done = gate::proposed(hub, msg, &limits, console, forge).await;
                self.work.wake();
                done
            }
            _ => store::deliver(hub, msg, &limits, self.live.forge().as_deref()).await,
        };
        let done = match done {
            // It can take back what a card did.
            Ok(()) if [RULES_CHANGED, ROLLED, ROLLED_BACK].contains(&kind) => {
                self.index.acts.heard(hub, msg).await
            }
            done => done,
        };
        match done {
            Ok(()) => Handled::Done,
            Err(Error::Refused(why)) => Handled::Refused(why.0),
            Err(Error::Hub(e)) => stuck(&msg.env.id, &e),
        }
    }

    /// The first reply to a request stays: where the hub gives it again, here or to another
    /// instance, the asker can have read it. It stays also where the same id is asked again while it
    /// is there: the hub gives it to that asker at once.
    async fn answer(&self, ctx: &Ctx, msg: &Message, reply: Reply) -> hub::Result<()> {
        ctx.hub.answer_if_empty(msg, reply.body(&msg.env.id)).await
    }

    async fn request(&self, ctx: &Ctx, msg: &Message) -> Reply {
        let kind = msg.env.kind.as_str();
        if ![INPUT, FIND, IMPORT].contains(&kind) {
            return Reply::refused(format!("{kind} is not a request of this unit"));
        }
        // v2 of the owner's words has the page's session. v1 stays while a face sends it.
        let v = match msg.env.v {
            2 if kind == INPUT => 2,
            _ => 1,
        };
        if msg.env.v != v || !schema::accepts(&format!("{kind}.v{v}"), &msg.body) {
            return Reply::refused(format!("not {kind}.v{v}"));
        }
        let hub = &self.noted(ctx);
        if kind == FIND {
            return self.find(hub, msg).await;
        }
        if kind == IMPORT {
            return self.import(hub, msg).await;
        }
        let again = "ask again under the same id";
        if let Err(e) = self.resume(hub).await {
            return Reply::refused(format!("the hub does not answer, {again}: {e}"));
        }
        let limits = self.live.effective(hub).await.limits();
        let taken = store::take(hub, msg, &limits, self.live.console().as_deref()).await;
        self.work.wake();
        match taken {
            Ok(Outcome::Taken(taken)) => done(taken),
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

    /// `close THREAD`: closed with no answer, and each act of it that is on its way ended. It
    /// states no word of the owner. While the hub is away it is `None`: the kit asks again under
    /// the same request, which goes on with what it began, and its one record says how it ended.
    async fn way_or_later(&self, ctx: &Ctx, req: &Message, ov: &Override) -> Option<WayOutcome> {
        if ov.way != CLOSE {
            let why = format!("{} is not a way of this unit", ov.way);
            return Some(WayOutcome::Refused(why));
        }
        let ev = Event {
            thread: ov.item.id.clone().unwrap_or_default(),
            id: req.env.id.clone(),
            sender: Sender::Operator,
            at: utc_stamp(req.env.time),
            seq: None,
            body: Body::Closed {
                reason: ov.reason.clone(),
                mended: false,
            },
        };
        let hub = &self.noted(ctx);
        let limits = self.live.effective(hub).await.limits();
        Some(match store::close_thread(hub, &ev, &limits).await {
            Ok(r) => {
                // The task that sends the acts does it too, once it comes to them.
                if let Err(e) = gate::clear(hub, &r.now).await {
                    tracing::warn!(
                        thread = ev.thread,
                        "an ended act is not cleared up yet: {e}"
                    );
                }
                self.work.wake();
                // An input that could not go on in this thread has its end now.
                self.unfinished.store(true, Ordering::Relaxed);
                WayOutcome::Done(Changed {
                    before: r.before,
                    after: Some(r.after),
                    revision: r.revision,
                    ..Changed::default()
                })
            }
            Err(Error::Hub(e @ (HubError::Unreachable { .. } | HubError::Denied { .. }))) => {
                tracing::warn!(thread = ev.thread, "a close is not finished: {e}");
                return None;
            }
            Err(e) => WayOutcome::Refused(e.to_string()),
        })
    }
}
