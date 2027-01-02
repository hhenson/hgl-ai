//! The hub in memory with a real hub's faults.
use super::*;
use std::sync::Mutex;

pub(crate) type Event = futures::future::BoxFuture<'static, ()>;

/// What this unit reads (a name, or a prefix, and null) or has written (with its
/// value).
pub(crate) type Call = fn(&str, &Value) -> bool;

pub(crate) struct Altered {
    pub hub: Arc<dyn hgl_ai_kit::Hub>,
    pub fail_revision: bool,
    pub interrupt_after: Option<u64>,
    pub fail_document: Option<(String, hgl_ai_kit::HubError)>,
    // A prefix whose names can be listed once, and not again.
    pub fail_relist: Option<&'static str>,
    // The first write of the waits document lands while its watch opens,
    // after the watch found no key and before it began.
    pub race: Mutex<Option<Event>>,
    // This happens once, before the first such read, after such a list or write, or
    // before such a prefix is held, so before its first look.
    pub during: Mutex<Option<(Call, Event)>>,
    // EVT places the stream no longer holds.
    pub expired: std::collections::BTreeSet<u64>,
    // NOTES gives no note by its place any more.
    pub notes_expired: bool,
    // The reply that the hub kept for a request. It gives this to the next
    // try, once that is sent. The hub in memory keeps none for a new try.
    pub kept: Mutex<Option<Message>>,
    // Reads by place in hand now, and the most at once.
    pub reads: Arc<Mutex<(usize, usize)>>,
    // The same for single steps over the events.
    pub steps: Arc<Mutex<(usize, usize)>>,
    // The same for reads of a document.
    pub gets: Arc<Mutex<(usize, usize)>>,
    // Told each time a reader of this document's watch has all there is and
    // waits for more.
    pub idle: Option<(&'static str, Arc<tokio::sync::Notify>)>,
    // Each operation, with what it is of.
    pub calls: Arc<Mutex<Vec<String>>>,
}

impl Altered {
    pub fn new(ctx: &Ctx) -> Self {
        Self {
            hub: ctx.hub.clone(),
            fail_revision: false,
            interrupt_after: None,
            fail_document: None,
            fail_relist: None,
            race: Mutex::new(None),
            during: Mutex::new(None),
            expired: Default::default(),
            notes_expired: false,
            kept: Mutex::new(None),
            reads: Default::default(),
            steps: Default::default(),
            gets: Default::default(),
            idle: None,
            calls: Default::default(),
        }
    }

    fn call(&self, what: &str, of: &str) {
        self.calls.lock().unwrap().push(format!("{what} {of}"));
    }

    async fn meet(&self, name: &str, value: &Value) {
        let event = self
            .during
            .lock()
            .unwrap()
            .take_if(|(call, _)| call(name, value));
        if let Some((_, event)) = event {
            event.await;
        }
    }

    fn holds(&self, place: &hgl_ai_kit::Place) -> bool {
        if place.stream == hgl_ai_kit::hub::EVENTS {
            !self.expired.contains(&place.seq)
        } else {
            !self.notes_expired
        }
    }
}

/// A read in hand, until it is done or given up.
struct Begun<'a>(&'a Mutex<(usize, usize)>);

impl Drop for Begun<'_> {
    fn drop(&mut self) {
        // A failed assertion can have poisoned it, and a panic here would hide that one.
        let mut reads = self.0.lock().unwrap_or_else(|e| e.into_inner());
        reads.0 -= 1;
    }
}

/// Count a read, and let every one asked for beside it begin.
async fn begin(reads: &Mutex<(usize, usize)>) -> Begun<'_> {
    {
        let mut reads = reads.lock().unwrap();
        reads.0 += 1;
        reads.1 = reads.1.max(reads.0);
    }
    let begun = Begun(reads);
    tokio::task::yield_now().await;
    begun
}

/// The same unit, with this event during its first such call.
pub(crate) fn during(ctx: &Ctx, call: Call, event: Event) -> Ctx {
    let mut ctx = ctx.clone();
    ctx.hub = Arc::new(Altered {
        during: Mutex::new(Some((call, event))),
        ..Altered::new(&ctx)
    });
    ctx
}

/// Replace the rules at the first matching call while handling one message.
/// Return the original rules so the test can restore them.
pub(super) async fn change_rules_during(
    p: &Player,
    ctx: &Ctx,
    dispatch: &Dispatch,
    message: &Message,
    call: Call,
    edit: impl FnOnce(&mut Value),
) -> Value {
    let key = "doc.rules.rules";
    let rules = p.connect("rules");
    let original = rules.doc_get(key).await.unwrap().unwrap();
    let mut replacement = original.value.clone();
    edit(&mut replacement);
    let revision = original.revision;
    let raced = during(
        ctx,
        call,
        Box::pin(async move {
            rules.doc_update(key, replacement, revision).await.unwrap();
        }),
    );
    let done = dispatch.handle(&raced, message).await;
    assert_eq!(
        done,
        Handled::Done,
        "{} {}",
        message.env.kind,
        message.place.seq
    );
    assert_ne!(
        ctx.hub.doc_get(key).await.unwrap().unwrap().revision,
        revision
    );
    original.value
}

/// The same unit, whose next request meets the kept reply to an earlier try.
pub(super) fn keeping(ctx: &Ctx, reply: Message) -> Ctx {
    let mut ctx = ctx.clone();
    ctx.hub = Arc::new(Altered {
        kept: Mutex::new(Some(reply)),
        ..Altered::new(&ctx)
    });
    ctx
}

/// The same unit, and a signal that its watch of this document waits.
pub(crate) fn idling(ctx: &Ctx, name: &'static str) -> (Ctx, Arc<tokio::sync::Notify>) {
    let idle = Arc::new(tokio::sync::Notify::new());
    let mut ctx = ctx.clone();
    ctx.hub = Arc::new(Altered {
        idle: Some((name, idle.clone())),
        ..Altered::new(&ctx)
    });
    (ctx, idle)
}

/// The same unit, and each operation that it asks of the hub.
pub(crate) fn counted(ctx: &Ctx) -> (Ctx, Arc<Mutex<Vec<String>>>) {
    let altered = Altered::new(ctx);
    let calls = altered.calls.clone();
    let mut ctx = ctx.clone();
    ctx.hub = Arc::new(altered);
    (ctx, calls)
}

/// Do this. Gives how often the held set of each prefix was asked for meanwhile.
pub(crate) async fn looks<T, const N: usize>(
    p: &Player,
    prefixes: [&str; N],
    work: impl Future<Output = T>,
) -> (T, [usize; N]) {
    const MOST: usize = 100;
    for prefix in prefixes {
        p.hub.cut(&format!("newest:{prefix}"), MOST);
    }
    let done = work.await;
    let own = p.connect("coordinator");
    let mut looks = [0; N];
    for (looks, prefix) in looks.iter_mut().zip(prefixes) {
        // What the work left of them is used up, and then the cut comes.
        let held = own.doc_hold(prefix).await.unwrap();
        for left in 0..=MOST {
            if held.newest().await.is_err() {
                *looks = MOST - left;
                break;
            }
        }
    }
    (done, looks)
}

/// Do this, with the event between the first look at the held set of the prefix and
/// the second.
pub(super) async fn after_a_look<T>(
    p: &Player,
    prefix: &str,
    event: Event,
    work: impl Future<Output = T>,
) -> T {
    let point = format!("newest:{prefix}");
    let [first, second] = [p.hub.gate(&point), p.hub.gate(&point)];
    let between = async {
        first.reached().await;
        first.open();
        second.reached().await;
        event.await;
        second.open();
        std::future::pending::<()>().await
    };
    tokio::select! {
        done = work => done,
        () = between => unreachable!(),
    }
}

/// The same unit once EVT has lost these places.
pub(super) fn expire(ctx: &Ctx, places: impl IntoIterator<Item = u64>) -> Ctx {
    let mut ctx = ctx.clone();
    ctx.hub = Arc::new(Altered {
        expired: places.into_iter().collect(),
        ..Altered::new(&ctx)
    });
    ctx
}

#[async_trait::async_trait]
impl hgl_ai_kit::Hub for Altered {
    fn identity(&self) -> &str {
        self.hub.identity()
    }
    fn host(&self) -> Option<&str> {
        self.hub.host()
    }
    fn clock(&self) -> Arc<dyn hgl_ai_kit::Clock> {
        self.hub.clock()
    }
    async fn publish(
        &self,
        event: hgl_ai_kit::Draft,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
        self.call("publish", &event.kind);
        self.hub.publish(event).await
    }
    async fn send_note(
        &self,
        seat: &str,
        note: hgl_ai_kit::Draft,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
        self.call("send_note", seat);
        self.hub.send_note(seat, note).await
    }
    async fn send_note_to(
        &self,
        seat: &hgl_ai_kit::Seat,
        note: hgl_ai_kit::Draft,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
        self.call("send_note_to", &note.kind);
        self.hub.send_note_to(seat, note).await
    }
    async fn request(
        &self,
        request: hgl_ai_kit::Draft,
        until: hgl_ai_kit::Time,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Answer> {
        self.call("request", &request.kind);
        let kept = self.kept.lock().unwrap().take();
        let sent = self.hub.request(request, until);
        let Some(reply) = kept else {
            return sent.await;
        };
        let answer = futures::FutureExt::now_or_never(sent);
        assert!(answer.is_none(), "answered at once: {answer:?}");
        Ok(hgl_ai_kit::Answer::Reply(Box::new(reply)))
    }
    async fn requests(&self, unit: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Deliveries> {
        self.hub.requests(unit).await
    }
    async fn pass(
        &self,
        request: &Message,
        host: &str,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::SendReceipt> {
        self.hub.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> hgl_ai_kit::hub::Result<()> {
        self.hub.answer(request, body).await
    }
    async fn consume(
        &self,
        durable: &str,
        filters: &[String],
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Deliveries> {
        self.hub.consume(durable, filters).await
    }
    async fn fetch(&self, id: &str) -> hgl_ai_kit::hub::Result<Option<Message>> {
        self.call("fetch", id);
        let found = self.hub.fetch(id).await?;
        Ok(found.filter(|m| self.holds(&m.place)))
    }
    async fn read_at(&self, place: &hgl_ai_kit::Place) -> hgl_ai_kit::hub::Result<Option<Message>> {
        self.call("read_at", &place.seq.to_string());
        if !self.holds(place) {
            return Ok(None);
        }
        if place.stream == hgl_ai_kit::hub::EVENTS {
            self.meet("read_at", &json!(place.seq)).await;
        }
        let _begun = begin(&self.reads).await;
        self.hub.read_at(place).await
    }
    async fn events_tail(&self) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Place> {
        self.hub.events_tail().await
    }
    async fn stream_state(&self, of: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::StreamState> {
        self.call("stream_state", of);
        self.hub.stream_state(of).await
    }
    async fn event_next(
        &self,
        filters: &[String],
        after: &hgl_ai_kit::Place,
        through: &hgl_ai_kit::Place,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::EventStep> {
        self.call("event_next", &filters.join(","));
        if filters.len() > 1 && self.interrupt_after == Some(after.seq) {
            return Err(hgl_ai_kit::HubError::Invalid("interrupted replay".into()));
        }
        let _begun = begin(&self.steps).await;
        self.hub.event_next(filters, after, through).await
    }
    async fn event_batch(
        &self,
        filters: &[String],
        after: &hgl_ai_kit::Place,
        through: &hgl_ai_kit::Place,
        limit: std::num::NonZeroUsize,
    ) -> hgl_ai_kit::hub::Result<Vec<hgl_ai_kit::EventStep>> {
        self.call("event_batch", &filters.join(","));
        self.hub.event_batch(filters, after, through, limit).await
    }
    async fn settled(
        &self,
        identity: &str,
        durable: &str,
        place: &hgl_ai_kit::Place,
    ) -> hgl_ai_kit::hub::Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> hgl_ai_kit::hub::Result<Option<hgl_ai_kit::Doc>> {
        self.call("doc_get", name);
        if let Some((_, e)) = self.fail_document.as_ref().filter(|(n, _)| n == name) {
            return Err(e.clone());
        }
        self.meet(name, &Value::Null).await;
        let _begun = begin(&self.gets).await;
        self.hub.doc_get(name).await
    }
    async fn doc_get_at(
        &self,
        name: &str,
        revision: hgl_ai_kit::Revision,
    ) -> hgl_ai_kit::hub::Result<Option<hgl_ai_kit::Doc>> {
        self.call("doc_get_at", name);
        if self.fail_revision {
            return Err(hgl_ai_kit::HubError::Invalid("revision read failed".into()));
        }
        self.meet(name, &json!(revision.0)).await;
        self.hub.doc_get_at(name, revision).await
    }
    async fn doc_create(
        &self,
        name: &str,
        value: Value,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revision> {
        self.call("doc_create", name);
        self.hub.doc_create(name, value).await
    }
    async fn doc_update(
        &self,
        name: &str,
        value: Value,
        revision: hgl_ai_kit::Revision,
    ) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revision> {
        self.call("doc_update", name);
        let saved = self.hub.doc_update(name, value.clone(), revision).await?;
        self.meet(name, &value).await;
        Ok(saved)
    }
    async fn doc_delete(
        &self,
        name: &str,
        revision: hgl_ai_kit::Revision,
    ) -> hgl_ai_kit::hub::Result<()> {
        self.call("doc_delete", name);
        self.hub.doc_delete(name, revision).await
    }
    async fn doc_watch(&self, name: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revisions> {
        self.call("doc_watch", name);
        if let Some((_, idle)) = self.idle.as_ref().filter(|(n, _)| *n == name) {
            let idle = idle.clone();
            let mut docs = self.hub.doc_watch(name).await?;
            let told = futures::stream::poll_fn(move |cx| {
                let next = futures::StreamExt::poll_next_unpin(&mut docs, cx);
                if next.is_pending() {
                    idle.notify_one();
                }
                next
            });
            return Ok(futures::StreamExt::boxed(told));
        }
        let race = if name == "doc.coordinator.waits" {
            self.race.lock().unwrap().take()
        } else {
            None
        };
        let Some(race) = race else {
            return self.hub.doc_watch(name).await;
        };
        let before = self.hub.doc_get(name).await?;
        race.await;
        let mut docs = self.hub.doc_watch(name).await?;
        if before.is_none() {
            futures::StreamExt::next(&mut docs).await;
        }
        Ok(docs)
    }
    async fn doc_watch_all(&self, prefix: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Revisions> {
        self.hub.doc_watch_all(prefix).await
    }
    async fn doc_hold(&self, prefix: &str) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Held> {
        self.call("doc_hold", prefix);
        self.meet(prefix, &Value::Null).await;
        self.hub.doc_hold(prefix).await
    }
    async fn doc_keys(&self, prefix: &str) -> hgl_ai_kit::hub::Result<Vec<String>> {
        let again = format!("doc_keys {prefix}");
        if self.fail_relist == Some(prefix) && self.calls.lock().unwrap().contains(&again) {
            return Err(hgl_ai_kit::HubError::Invalid(
                "second listing failed".into(),
            ));
        }
        self.call("doc_keys", prefix);
        let keys = self.hub.doc_keys(prefix).await?;
        self.meet(prefix, &Value::Null).await;
        Ok(keys)
    }
}
