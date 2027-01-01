//! A builder that starts beside the one it replaces (hgl-ai#4090), or that has
//! `builder.lock` and is still reading the working copies and state (hgl-ai#5257). It is
//! up and healthy at once, and until startup finishes it is given no work. Moved from
//! `units/tester/src/service/standby.rs`.
use super::Builder;
use crate::{lock::FileLock, waits::Live};
use async_trait::async_trait;
use futures::{StreamExt, stream};
use hgl_ai_kit::{
    Answer, Check, Clock, Ctx, Deliveries, Doc, Draft, Handled, Hub, HubError, Message, Override,
    Place, Reply, Revision, Revisions, Seat, SendReceipt, Time, Unit, WayOutcome, hub::Result,
};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::watch;

const HEALTH: &str = "req.builder.health";
const NO_WORK: &str = "no build until the other builder takes no more work";
const STARTING: &str = "reads the working copies";
const STARTING_WORK: &str = "no build until startup finishes";

/// `hub` for the service of a standby or starting builder, and what opens it once this
/// builder has started. `starting`: this builder already holds `builder.lock`, so the event
/// consumer can open immediately inside the kit's predecessor scope without pulling.
pub(crate) fn hub(
    hub: Arc<dyn Hub>,
    waits: Live,
    starting: bool,
) -> (Arc<dyn Hub>, watch::Sender<bool>) {
    let (open, live) = watch::channel(false);
    let standby = Standby {
        hub,
        live,
        waits,
        starting,
    };
    (Arc::new(standby), open)
}

/// Wait for the lock on `path`. If nobody waits any longer, it is let go.
pub(crate) async fn lock(path: PathBuf) -> std::io::Result<FileLock> {
    crate::lock::apart(move || FileLock::lock(&path)).await?
}

/// The unit of a service that can start before its builder, which needs the lane.
#[derive(Clone, Default)]
pub(crate) struct Late {
    builder: Arc<OnceLock<Builder>>,
    /// This builder holds `builder.lock` and is reading the working copies and state.
    starting: Arc<AtomicBool>,
}

impl Late {
    /// `starting`: this builder already holds `builder.lock`; `false` while another holds it.
    pub(crate) fn new(starting: bool) -> Self {
        Self {
            builder: Arc::new(OnceLock::new()),
            starting: Arc::new(AtomicBool::new(starting)),
        }
    }

    /// The other builder takes no more work and this one holds `builder.lock`.
    pub(crate) fn starting(&self) {
        self.starting.store(true, Ordering::Release);
    }

    /// The builder has started. Called once.
    pub(crate) fn begin(&self, builder: Builder) {
        let _ = self.builder.set(builder);
    }

    fn no_work(&self) -> &'static str {
        if self.starting.load(Ordering::Acquire) {
            STARTING_WORK
        } else {
            NO_WORK
        }
    }
}

#[async_trait]
impl Unit for Late {
    async fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        if let Some(builder) = self.builder.get() {
            return builder.checks(ctx).await;
        }
        if self.starting.load(Ordering::Acquire) {
            vec![Check::ok("starting", STARTING)]
        } else {
            vec![Check::ok("standby", NO_WORK)]
        }
    }
    async fn request_host(&self, ctx: &Ctx, m: &Message) -> Result<Option<String>> {
        match self.builder.get() {
            Some(builder) => builder.request_host(ctx, m).await,
            // [`Standby`] lets none through. An error leaves it to the hub.
            None => Err(HubError::Invalid(self.no_work().into())),
        }
    }
    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        match self.builder.get() {
            Some(builder) => builder.request(ctx, m).await,
            None => Reply::refused(self.no_work()),
        }
    }
    async fn answer(&self, ctx: &Ctx, m: &Message, reply: Reply) -> Result<()> {
        match self.builder.get() {
            Some(builder) => builder.answer(ctx, m, reply).await,
            None => ctx.hub.answer(m, reply.body(&m.env.id)).await,
        }
    }
    async fn answer_or_later(&self, ctx: &Ctx, m: &Message, reply: Reply) -> Result<bool> {
        match self.builder.get() {
            Some(builder) => builder.answer_or_later(ctx, m, reply).await,
            None => self.answer(ctx, m, reply).await.map(|()| true),
        }
    }
    async fn way(&self, ctx: &Ctx, m: &Message, ov: &Override) -> WayOutcome {
        match self.builder.get() {
            Some(builder) => builder.way(ctx, m, ov).await,
            None => WayOutcome::Refused(self.no_work().into()),
        }
    }
    async fn way_or_later(&self, ctx: &Ctx, m: &Message, ov: &Override) -> Option<WayOutcome> {
        match self.builder.get() {
            Some(builder) => builder.way_or_later(ctx, m, ov).await,
            None => Some(WayOutcome::Refused(self.no_work().into())),
        }
    }
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        match self.builder.get() {
            Some(builder) => builder.handle(ctx, m).await,
            None => Handled::Stuck(self.no_work().into()),
        }
    }
}

struct Standby {
    hub: Arc<dyn Hub>,
    live: watch::Receiver<bool>,
    waits: Live,
    starting: bool,
}

#[async_trait]
impl Hub for Standby {
    /// Both builders read one consumer, so either can be given a request. This one
    /// returns all but health, for the other or for itself later.
    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        let (live, waits) = (self.live.clone(), self.waits.clone());
        let given = self.hub.requests(unit).await?;
        let mine = given.filter_map(move |d| {
            let (live, waits) = (live.clone(), waits.clone());
            async move {
                let health = |m: &Message| m.env.kind == HEALTH;
                let d = match d {
                    Ok(d) if !*live.borrow() && !d.message.as_ref().is_ok_and(health) => d,
                    d => return Some(d),
                };
                // One that is not returned comes again after the hub's own wait.
                if let Err(e) = d.nak(waits.get().standby_return).await {
                    tracing::warn!(place = ?d.place(), %e, "cannot return a request");
                }
                None
            }
        });
        Ok(mine.boxed())
    }
    /// Opened late on a standby, as an open consumer would take events from the other
    /// builder. On an ordinary start (`starting`), open immediately inside the kit's
    /// `Former::of` scope so predecessor tracking stays active, and hold polling until
    /// `live` opens (hgl-ai#5257).
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        let mut live = self.live.clone();
        if self.starting {
            let events = self.hub.consume(durable, filters).await?;
            let opened = async move {
                if live.wait_for(|live| *live).await.is_err() {
                    std::future::pending::<()>().await;
                }
                events
            };
            return Ok(stream::once(opened).flatten().boxed());
        }
        let (hub, durable, filters) = (self.hub.clone(), durable.to_owned(), filters.to_vec());
        let opened = async move {
            if live.wait_for(|live| *live).await.is_err() {
                std::future::pending::<()>().await;
            }
            match hub.consume(&durable, &filters).await {
                Ok(events) => events,
                Err(e) => stream::iter([Err(e)]).boxed(),
            }
        };
        Ok(stream::once(opened).flatten().boxed())
    }

    fn identity(&self) -> &str {
        self.hub.identity()
    }
    fn host(&self) -> Option<&str> {
        self.hub.host()
    }
    fn clock(&self) -> Arc<dyn Clock> {
        self.hub.clock()
    }
    async fn publish(&self, event: Draft) -> Result<SendReceipt> {
        self.hub.publish(event).await
    }
    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        self.hub.send_note(seat, note).await
    }
    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        self.hub.send_note_to(seat, note).await
    }
    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        self.hub.request(request, until).await
    }
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer(request, body).await
    }
    async fn answer_if_empty(&self, request: &Message, body: Value) -> Result<()> {
        self.hub.answer_if_empty(request, body).await
    }
    async fn replace_reply(
        &self,
        target: &hgl_ai_kit::hub::ReplyTarget,
        body: Value,
    ) -> Result<()> {
        self.hub.replace_reply(target, body).await
    }
    async fn answer_first(&self, request: &Message, body: Value) -> Result<bool> {
        self.hub.answer_first(request, body).await
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.hub.fetch(id).await
    }
    async fn read_at(&self, place: &Place) -> Result<Option<Message>> {
        self.hub.read_at(place).await
    }
    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> Result<hgl_ai_kit::EventStep> {
        self.hub.event_next(filters, after, through).await
    }
    async fn stream_state(&self, of: &str) -> Result<hgl_ai_kit::StreamState> {
        self.hub.stream_state(of).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.hub.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.hub.doc_get_at(name, revision).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.hub.doc_create(name, value).await
    }
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.hub.doc_update(name, value, revision).await
    }
    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.hub.doc_delete(name, revision).await
    }
    async fn doc_purge_before(&self, name: &str, keep: Revision, created: Time) -> Result<()> {
        self.hub.doc_purge_before(name, keep, created).await
    }
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.hub.doc_watch(name).await
    }
    async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
        self.hub.doc_watch_all(prefix).await
    }
    async fn doc_hold(&self, prefix: &str) -> Result<hgl_ai_kit::Held> {
        self.hub.doc_hold(prefix).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.hub.doc_keys(prefix).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;
    use serde_json::json;

    #[tokio::test]
    async fn standby_trims_recovered_history_after_ack_and_keeps_newer_writes() {
        struct Recover(AtomicBool);

        #[async_trait]
        impl Unit for Recover {
            async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
                if self.0.swap(false, Ordering::Relaxed) {
                    Handled::Stuck("waiting to recover".into())
                } else {
                    Handled::Done
                }
            }
        }

        let (memory, clock) = MemoryHub::scripted();
        memory.rights(&crate::rights(false));
        let writer = Arc::new(memory.connect("builder"));
        let (standby, open) = hub(writer.clone(), Live::default(), true);
        open.send_replace(true);
        let event = "evt.lander.landed";
        let sent = memory
            .connect("lander")
            .publish(Draft::new(event, json!({})))
            .await
            .unwrap();
        let ack = memory.gate(&format!("ack:{}", sent.place));
        let name = format!("doc.builder.stuck.{}", sent.id);
        let retry = chrono::Duration::seconds(30);
        let mut service = hgl_ai_kit::Service::new("builder", "v1", standby)
            .boot(clock.now(), None)
            .started(clock.now())
            .consume(&[event])
            .retry(retry)
            .start(Recover(AtomicBool::new(true)))
            .await
            .unwrap();

        service.wait(|s| s.stuck.is_some()).await;
        let stuck = writer.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(stuck.value["hold"], "stuck");
        clock.advance(retry);
        ack.reached().await;
        let past = writer.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(past.value["hold"], "past");
        assert_eq!(
            writer.doc_get_at(&name, stuck.revision).await.unwrap(),
            Some(stuck.clone())
        );

        let mut value = past.value.clone();
        value["why"] = json!("newer write");
        let newer = writer
            .doc_update(&name, value, past.revision)
            .await
            .unwrap();
        let current = writer.doc_get(&name).await.unwrap().unwrap();
        assert_eq!(current.revision, newer);
        ack.open();
        service.wait(|s| !s.handled.is_empty()).await;

        assert!(
            writer
                .doc_get_at(&name, stuck.revision)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            writer.doc_get_at(&name, past.revision).await.unwrap(),
            Some(past)
        );
        assert_eq!(writer.doc_get(&name).await.unwrap(), Some(current));
        service.stop().await.unwrap();
    }

    /// A wait that is given up does not keep the lock that it then gets.
    #[tokio::test]
    async fn the_lock_is_waited_for_and_not_kept_by_a_wait_that_is_given_up() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.lock");
        let a = FileLock::try_lock(&p).unwrap().unwrap();
        let mut given_up = Box::pin(lock(p.clone()));
        assert!(futures::poll!(&mut given_up).is_pending());
        drop(given_up);
        let mut b = Box::pin(lock(p.clone()));
        assert!(futures::poll!(&mut b).is_pending());
        drop(a);
        let _b = b.await.unwrap();
        assert!(FileLock::try_lock(&p).unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_that_a_standby_returned_is_its_own_once_it_is_opened() {
        let (memory, clock) = MemoryHub::scripted();
        memory.rights(&crate::rights(false));
        memory.unit("bridge", "bridge", true);
        let (standby, open) = hub(Arc::new(memory.connect("builder")), Live::default(), false);
        let mut requests = standby.requests("builder").await.unwrap();
        let bridge = memory.connect("bridge.host-a");
        let until = clock.now() + chrono::Duration::hours(1);
        let ask = json!({"id":"20261218-163500-4c2a19","step":null});
        let ask = Draft::new("req.builder.log", ask);
        let asked = tokio::spawn(async move { bridge.request(ask, until).await });
        let is_log = |s: &hgl_ai_kit::hub::memory::Stored| s.subject == "req.builder.log";
        memory.until(|h| h.stored().iter().any(is_log)).await;
        assert!(futures::poll!(requests.next()).is_pending());

        open.send_replace(true);
        assert!(futures::poll!(requests.next()).is_pending());
        clock.advance(chrono::Duration::seconds(2));
        let given = requests.next().await.unwrap().unwrap();
        assert_eq!(
            (given.subject.as_str(), given.delivered),
            ("req.builder.log", 2)
        );
        asked.abort();
    }

    /// hgl-ai#5257
    #[tokio::test]
    async fn late_reports_standby_then_starting_until_the_builder_begins() {
        let (memory, _) = MemoryHub::scripted();
        let ctx = Ctx {
            unit: "builder".into(),
            hub: Arc::new(memory.connect("builder")),
        };
        let standby = Late::new(false);
        assert_eq!(standby.checks(&ctx).await, [Check::ok("standby", NO_WORK)]);
        standby.starting();
        assert_eq!(
            standby.checks(&ctx).await,
            [Check::ok("starting", STARTING)]
        );
        let starting = Late::new(true);
        assert_eq!(
            starting.checks(&ctx).await,
            [Check::ok("starting", STARTING)]
        );
    }

    tokio::task_local! {
        static IN_OPEN_SCOPE: bool;
    }

    struct ScopedHub {
        hub: Arc<dyn Hub>,
        opened: Arc<std::sync::Mutex<Vec<bool>>>,
    }

    #[async_trait]
    impl Hub for ScopedHub {
        async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
            let in_scope = IN_OPEN_SCOPE.try_with(|v| *v).unwrap_or(false);
            self.opened.lock().unwrap().push(in_scope);
            self.hub.consume(durable, filters).await
        }
        fn identity(&self) -> &str {
            self.hub.identity()
        }
        fn host(&self) -> Option<&str> {
            self.hub.host()
        }
        fn clock(&self) -> Arc<dyn Clock> {
            self.hub.clock()
        }
        async fn publish(&self, event: Draft) -> Result<SendReceipt> {
            self.hub.publish(event).await
        }
        async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
            self.hub.send_note(seat, note).await
        }
        async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
            self.hub.send_note_to(seat, note).await
        }
        async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
            self.hub.request(request, until).await
        }
        async fn requests(&self, unit: &str) -> Result<Deliveries> {
            self.hub.requests(unit).await
        }
        async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
            self.hub.pass(request, host).await
        }
        async fn answer(&self, request: &Message, body: Value) -> Result<()> {
            self.hub.answer(request, body).await
        }
        async fn answer_first(&self, request: &Message, body: Value) -> Result<bool> {
            self.hub.answer_first(request, body).await
        }
        async fn fetch(&self, id: &str) -> Result<Option<Message>> {
            self.hub.fetch(id).await
        }
        async fn read_at(&self, place: &Place) -> Result<Option<Message>> {
            self.hub.read_at(place).await
        }
        async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
            self.hub.settled(identity, durable, place).await
        }
        async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
            self.hub.doc_get(name).await
        }
        async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
            self.hub.doc_get_at(name, revision).await
        }
        async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
            self.hub.doc_create(name, value).await
        }
        async fn doc_update(&self, name: &str, v: Value, rev: Revision) -> Result<Revision> {
            self.hub.doc_update(name, v, rev).await
        }
        async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
            self.hub.doc_delete(name, revision).await
        }
        async fn doc_watch(&self, name: &str) -> Result<Revisions> {
            self.hub.doc_watch(name).await
        }
        async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
            self.hub.doc_watch_all(prefix).await
        }
        async fn doc_hold(&self, prefix: &str) -> Result<hgl_ai_kit::Held> {
            self.hub.doc_hold(prefix).await
        }
        async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
            self.hub.doc_keys(prefix).await
        }
    }

    /// hgl-ai#5257: ordinary start opens the event consumer inside the kit's `Former::of`
    /// scope so predecessor tracking works, while still holding deliveries until open.
    #[tokio::test]
    async fn an_ordinary_start_opens_the_event_consumer_in_scope_without_pulling() {
        let (memory, _) = MemoryHub::scripted();
        memory.rights(&crate::rights(false));
        let lander = memory.connect("lander");
        let filters = vec!["evt.lander.landed".to_owned()];

        let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
        let inner = Arc::new(ScopedHub {
            hub: Arc::new(memory.connect("builder")),
            opened: opened.clone(),
        });
        let (starting, open) = hub(inner, Live::default(), true);
        let mut events = IN_OPEN_SCOPE
            .scope(true, starting.consume("builder", &filters))
            .await
            .unwrap();
        assert_eq!(*opened.lock().unwrap(), [true]);

        lander
            .publish(Draft::new("evt.lander.landed", json!({})))
            .await
            .unwrap();
        assert!(futures::poll!(events.next()).is_pending());
        open.send_replace(true);
        let given = events.next().await.unwrap().unwrap();
        assert_eq!(given.subject, "evt.lander.landed");
        given.ack().await.unwrap();

        // Standby leaves the consumer closed while another builder holds the lock.
        let standby_opened = Arc::new(std::sync::Mutex::new(Vec::new()));
        let inner = Arc::new(ScopedHub {
            hub: Arc::new(memory.connect("builder")),
            opened: standby_opened.clone(),
        });
        let (standby, open_standby) = hub(inner, Live::default(), false);
        let mut standby_events = IN_OPEN_SCOPE
            .scope(true, standby.consume("builder", &filters))
            .await
            .unwrap();
        assert!(standby_opened.lock().unwrap().is_empty());
        lander
            .publish(Draft::new("evt.lander.landed", json!({})))
            .await
            .unwrap();
        assert!(futures::poll!(standby_events.next()).is_pending());
        assert!(standby_opened.lock().unwrap().is_empty());
        open_standby.send_replace(true);
        let given = standby_events.next().await.unwrap().unwrap();
        assert_eq!(given.subject, "evt.lander.landed");
        assert_eq!(*standby_opened.lock().unwrap(), [false]);
    }
}
