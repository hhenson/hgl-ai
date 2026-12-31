//! Drop the replacement write's response and fail its first readback.
//! The memory hub's own cut can independently prevent the write itself.
use async_trait::async_trait;
use futures::StreamExt;
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Doc, Draft, Held, Hub, HubError, Message, Place, Revision,
    Revisions, Seat, SendReceipt, StreamState, Time, hub::Result,
};
use serde_json::Value;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Notify, oneshot};

pub(crate) struct Cut {
    hub: Arc<dyn Hub>,
    create_reply: Mutex<Option<(String, oneshot::Receiver<()>)>>,
    watch_gap: Mutex<Option<String>>,
    pub creating: Notify,
    open_watch: Notify,
    watch_setup: Mutex<Option<oneshot::Receiver<()>>>,
    pub setup_pending: Notify,
    full_list: Mutex<Option<String>>,
    pub holds: AtomicUsize,
    pub document_calls: AtomicUsize,
    delayed: Mutex<Option<(String, oneshot::Sender<Value>)>>,
    readback: Mutex<Option<String>>,
    lose_update: Mutex<Option<String>>,
    pub late_update: Mutex<Option<String>>,
    pending_update: Mutex<Option<(String, Value, Revision)>>,
    pub reads: AtomicUsize,
    pub offline: Mutex<Option<String>>,
    pub empty_read: Notify,
    pub stop_on_hold: Mutex<Option<(String, Arc<Notify>)>>,
    denied_watches: Mutex<Option<String>>,
    pub watch_denied: Notify,
    unreadable: Mutex<Option<(String, usize)>>,
    pub read_failed: Notify,
    pub create_failed: Notify,
    pub publish_failed: Notify,
    published: Mutex<Vec<String>>,
    stalled: Mutex<Option<String>>,
    pub publish_stalled: Notify,
    competing: Mutex<Option<(String, usize, Change)>>,
    given_watch: Mutex<Option<Revisions>>,
    expired: Mutex<Option<(String, Revision)>>,
    writer: Mutex<Option<(Arc<dyn Hub>, String)>>,
}

type Change = Box<dyn Fn(&mut Value) + Send + Sync>;

impl Cut {
    pub fn new(hub: Arc<dyn Hub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            create_reply: Mutex::default(),
            watch_gap: Mutex::default(),
            creating: Notify::new(),
            open_watch: Notify::new(),
            watch_setup: Mutex::default(),
            setup_pending: Notify::new(),
            full_list: Mutex::default(),
            holds: AtomicUsize::new(0),
            document_calls: AtomicUsize::new(0),
            delayed: Mutex::default(),
            readback: Mutex::default(),
            lose_update: Mutex::default(),
            late_update: Mutex::default(),
            pending_update: Mutex::default(),
            reads: AtomicUsize::default(),
            offline: Mutex::default(),
            empty_read: Notify::new(),
            stop_on_hold: Mutex::default(),
            denied_watches: Mutex::default(),
            watch_denied: Notify::new(),
            unreadable: Mutex::default(),
            read_failed: Notify::new(),
            create_failed: Notify::new(),
            publish_failed: Notify::new(),
            published: Mutex::default(),
            stalled: Mutex::default(),
            publish_stalled: Notify::new(),
            competing: Mutex::default(),
            given_watch: Mutex::default(),
            expired: Mutex::default(),
            writer: Mutex::default(),
        })
    }

    /// The next watch is this one, whatever it is of.
    pub fn give_watch(&self, watch: Revisions) {
        *self.given_watch.lock().unwrap() = Some(watch);
    }

    /// The hub no longer has this revision, as after more writes than its history keeps.
    pub fn expire(&self, name: &str, revision: Revision) {
        *self.expired.lock().unwrap() = Some((name.into(), revision));
    }

    /// `by` writes the document `name` before each read of a revision.
    pub fn write_at_reads(&self, by: Arc<dyn Hub>, name: &str) {
        *self.writer.lock().unwrap() = Some((by, name.into()));
    }

    pub fn lose_update_and_readback(&self, name: &str) {
        *self.lose_update.lock().unwrap() = Some(name.into());
    }

    pub fn fail_next_read(&self, name: &str) {
        self.fail_read_after(name, 0);
    }

    pub fn hold_create_reply(&self, name: &str) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        *self.create_reply.lock().unwrap() = Some((name.into(), rx));
        tx
    }

    pub fn deny_watches(&self, prefix: &str) {
        *self.denied_watches.lock().unwrap() = Some(prefix.into());
    }

    #[cfg(all(unix, feature = "integration"))]
    pub fn commit_during_watch(&self, name: &str) {
        *self.watch_gap.lock().unwrap() = Some(name.into());
    }

    #[cfg(all(unix, feature = "integration"))]
    pub fn hold_watch_setup(&self) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        *self.watch_setup.lock().unwrap() = Some(rx);
        tx
    }

    pub fn exhaust_next_listing(&self, prefix: &str) {
        *self.full_list.lock().unwrap() = Some(prefix.into());
    }

    #[cfg(all(unix, feature = "integration"))]
    pub fn delay_create(&self, name: &str) -> oneshot::Receiver<Value> {
        let (tx, rx) = oneshot::channel();
        *self.delayed.lock().unwrap() = Some((name.into(), tx));
        rx
    }

    /// Another writer changes `name` just before its update number `skip`,
    /// which then finds a newer revision.
    pub fn compete(
        &self,
        name: &str,
        skip: usize,
        change: impl Fn(&mut Value) + Send + Sync + 'static,
    ) {
        *self.competing.lock().unwrap() = Some((name.into(), skip, Box::new(change)));
    }

    pub fn competed(&self) -> bool {
        self.competing.lock().unwrap().is_none()
    }

    /// From now on no event of `kind` gets an answer.
    #[cfg(all(unix, feature = "integration"))]
    pub fn stall_publish(&self, kind: &str) {
        *self.stalled.lock().unwrap() = Some(kind.into());
    }

    /// Every attempt to publish an event of `kind`: also one that failed, is still held
    /// or repeats an event that the hub has.
    #[cfg(all(unix, feature = "integration"))]
    pub fn attempts(&self, kind: &str) -> usize {
        let published = self.published.lock().unwrap();
        published.iter().filter(|k| *k == kind).count()
    }

    pub fn fail_read_after(&self, name: &str, skip: usize) {
        *self.unreadable.lock().unwrap() = Some((name.into(), skip));
    }
}

fn lost() -> HubError {
    HubError::Unreachable {
        url: "memory".into(),
        reason: "lost response".into(),
    }
}

#[async_trait]
impl Hub for Cut {
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.document_calls.fetch_add(1, Ordering::SeqCst);
        if self
            .late_update
            .lock()
            .unwrap()
            .take_if(|k| k == name)
            .is_some()
        {
            *self.pending_update.lock().unwrap() = Some((name.into(), value, revision));
            return Err(lost());
        }
        let rival = self.competing.lock().unwrap().take_if(|(key, skip, _)| {
            let due = key == name && *skip == 0;
            if key == name && !due {
                *skip -= 1;
            }
            due
        });
        if let Some((_, _, change)) = rival {
            let mut doc = self.hub.doc_get(name).await?.unwrap();
            change(&mut doc.value);
            self.hub.doc_update(name, doc.value, doc.revision).await?;
            let result = self.hub.doc_update(name, value, revision).await;
            assert!(matches!(result, Err(HubError::Conflict { .. })));
            return result;
        }
        let replacing = value["replaced"]["override"].is_string();
        let result = self.hub.doc_update(name, value, revision).await;
        let lost_update = self.lose_update.lock().unwrap().take_if(|key| key == name);
        if replacing || lost_update.is_some() {
            self.fail_next_read(name);
            return Err(lost());
        }
        result
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.document_calls.fetch_add(1, Ordering::SeqCst);
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self
            .unreadable
            .lock()
            .unwrap()
            .take_if(|(key, skip)| {
                if key != name {
                    return false;
                }
                if *skip == 0 {
                    return true;
                }
                *skip -= 1;
                false
            })
            .is_some()
        {
            self.read_failed.notify_one();
            return Err(lost());
        }
        if self.offline.lock().unwrap().as_deref() == Some(name) {
            return Err(lost());
        }
        let doc = self.hub.doc_get(name).await?;
        let pending = self
            .pending_update
            .lock()
            .unwrap()
            .take_if(|(k, _, _)| k == name);
        if let Some((_, value, revision)) = pending {
            self.hub.doc_update(name, value, revision).await?;
        }
        if doc.is_none()
            && self
                .readback
                .lock()
                .unwrap()
                .take_if(|k| k == name)
                .is_some()
        {
            self.empty_read.notify_one();
        }
        Ok(doc)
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
        self.published.lock().unwrap().push(event.kind.clone());
        if self.stalled.lock().unwrap().as_ref() == Some(&event.kind) {
            self.publish_stalled.notify_one();
            std::future::pending::<()>().await;
        }
        let sent = self.hub.publish(event).await;
        if sent.is_err() {
            self.publish_failed.notify_one();
        }
        sent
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
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.hub.consume(durable, filters).await
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.hub.fetch(id).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.document_calls.fetch_add(1, Ordering::SeqCst);
        let writer = self.writer.lock().unwrap().clone();
        if let Some((by, other)) = writer {
            match by.doc_get(&other).await? {
                Some(d) => by.doc_update(&other, Value::Null, d.revision).await?,
                None => by.doc_create(&other, Value::Null).await?,
            };
        }
        let expired = self.expired.lock().unwrap().clone();
        if expired.is_some_and(|(key, gone)| key == name && gone == revision) {
            return Ok(None);
        }
        self.hub.doc_get_at(name, revision).await
    }
    async fn stream_state(&self, of: &str) -> Result<StreamState> {
        self.hub.stream_state(of).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.document_calls.fetch_add(1, Ordering::SeqCst);
        if let Some((_, tx)) = self.delayed.lock().unwrap().take_if(|(k, _)| k == name) {
            *self.readback.lock().unwrap() = Some(name.into());
            tx.send(value).unwrap();
            return Err(lost());
        }
        if self.watch_gap.lock().unwrap().as_deref() == Some(name) {
            self.creating.notify_one();
            self.open_watch.notified().await;
        }
        let revision = self.hub.doc_create(name, value).await.inspect_err(|e| {
            if matches!(e, HubError::Unreachable { .. }) {
                self.create_failed.notify_one();
            }
        })?;
        let held = self
            .create_reply
            .lock()
            .unwrap()
            .take_if(|(k, _)| k == name);
        if let Some((_, reply)) = held {
            reply.await.map_err(|_| lost())?;
        }
        Ok(revision)
    }
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.document_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(given) = self.given_watch.lock().unwrap().take() {
            return Ok(given);
        }
        let gap = self.watch_gap.lock().unwrap().take_if(|k| k == name);
        let mut rows = self.hub.doc_watch(name).await?;
        if gap.is_some() {
            // Model an absent KV entry followed by stream status including
            // the new row. The watch starts at the following sequence.
            assert!(self.hub.doc_get(name).await?.is_none());
            self.open_watch.notify_one();
            let skipped = rows.next().await.unwrap()?;
            assert_eq!(skipped.value["status"], "queued");
            let setup = self.watch_setup.lock().unwrap().take();
            if let Some(resume) = setup {
                self.setup_pending.notify_one();
                resume.await.map_err(|_| lost())?;
            }
        }
        if self
            .denied_watches
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|prefix| name.starts_with(prefix))
        {
            self.watch_denied.notify_one();
            return Err(HubError::Invalid("consumer limit reached".into()));
        }
        Ok(rows)
    }
    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.document_calls.fetch_add(1, Ordering::SeqCst);
        self.hub.doc_delete(name, revision).await
    }
    async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
        self.document_calls.fetch_add(1, Ordering::SeqCst);
        if self.denied_watches.lock().unwrap().as_deref() == Some(prefix) {
            return Err(HubError::Invalid("consumer limit reached".into()));
        }
        self.hub.doc_watch_all(prefix).await
    }
    async fn doc_hold(&self, prefix: &str) -> Result<Held> {
        self.document_calls.fetch_add(1, Ordering::SeqCst);
        self.holds.fetch_add(1, Ordering::SeqCst);
        let held = self.hub.doc_hold(prefix).await?;
        if let Some((_, stop)) = self
            .stop_on_hold
            .lock()
            .unwrap()
            .take_if(|(name, _)| name == prefix)
        {
            stop.notify_one();
        }
        Ok(held)
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.document_calls.fetch_add(1, Ordering::SeqCst);
        if self
            .full_list
            .lock()
            .unwrap()
            .take_if(|p| p == prefix)
            .is_some()
        {
            return Err(HubError::Invalid(
                "opening KV_tester/reader: JetStream error: maximum consumers limit reached (code 400, error code 10026)".into()
            ));
        }
        self.hub.doc_keys(prefix).await
    }
}
