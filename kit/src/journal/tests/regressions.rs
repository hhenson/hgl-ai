//! Regressions for hgl-ai#8793 (points 1 through 4).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt as _;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::*;
use crate::Reply;
use crate::clock::Time;
use crate::hub::memory::MemoryClient;
use crate::hub::{Deliveries, Doc, Revisions, SendReceipt, StreamState};

/// Run `a.wait()` until the lane is about to persist the answer, drop the wait without
/// writing, and wait for the answerer to finish acknowledging the request.
async fn stop_before_save(hub: &MemoryHub, a: &Lane, acked: &tokio::sync::Notify) {
    let save = hub.gate("put:doc.worker.lane.a");
    let mut waiting = Box::pin(a.wait());
    tokio::select! {
        biased;
        () = save.reached() => {}
        res = &mut waiting => panic!("wait ended before saving reply: {res:?}"),
    }
    drop(waiting);
    acked.notified().await;
    save.open();
}

/// Point 1: on a hub whose `reply_age_seconds` is two hours (the default of a new hub),
/// a six-hour ask must not be accepted and replayed into a second execution after three hours.
#[tokio::test]
async fn an_ask_never_runs_twice_after_the_hub_forgets_its_reply() {
    let (hub, clock) = MemoryHub::scripted();
    hub.keep_receipts();
    hub.reply_age(Duration::from_secs(7200));
    hub.only("req.other.work", &["worker"]);

    let other = hub.connect("other");
    let mut requests = other.requests("other").await.unwrap();
    let runs = Arc::new(AtomicUsize::new(0));
    let acked = Arc::new(tokio::sync::Notify::new());
    let server = tokio::spawn({
        let runs = runs.clone();
        let acked = acked.clone();
        async move {
            while let Some(d) = requests.next().await {
                let d = d.unwrap();
                let m = d.message.as_ref().unwrap();
                let count = runs.fetch_add(1, Ordering::SeqCst) + 1;
                other
                    .answer(m, Reply::value(json!(count)).body(&m.env.id))
                    .await
                    .unwrap();
                d.ack().await.unwrap();
                acked.notify_one();
            }
        }
    });

    let a = lane(&hub, "a").await;
    let ask = |body, wait| Effect::Ask {
        request: Draft::new("req.other.work", body),
        until: clock.now() + wait,
    };
    let committed = a
        .commit(&(), vec![ask(Value::Null, chrono::Duration::hours(6))])
        .await;
    if committed.is_ok() {
        stop_before_save(&hub, &a, &acked).await;
        clock.advance(chrono::Duration::hours(3));
        let a = lane(&hub, "a").await;
        a.wait().await.unwrap();
    }
    assert!(
        matches!(committed, Err(HubError::Invalid(_))) && runs.load(Ordering::SeqCst) == 0,
        "a 6-hour ask must be refused rather than run {} times",
        runs.load(Ordering::SeqCst)
    );

    // Even at the minimum allowed reply_age_seconds (10 min), a 5-minute ask never runs twice:
    // replaying before `until` reads the cached reply, and replaying past `until` (even past
    // `reply_age_seconds`) yields `NoAnswer` without re-sending.
    hub.reply_age(crate::testing::layout::MIN_REPLY_AGE);
    let over_min = a
        .commit(&(), vec![ask(Value::Null, chrono::Duration::minutes(6))])
        .await;
    assert!(matches!(over_min, Err(HubError::Invalid(_))));

    let id1 = a
        .commit(&(), vec![ask(json!("first"), chrono::Duration::minutes(5))])
        .await
        .unwrap()
        .remove(0)
        .id;
    stop_before_save(&hub, &a, &acked).await;
    clock.advance(chrono::Duration::minutes(4));
    let a = lane(&hub, "a").await;
    a.wait().await.unwrap();
    let Some(Cause::Answer {
        ask: got,
        answer: Answer::Reply(reply),
    }) = a.cause().await.unwrap()
    else {
        panic!("expected cached reply");
    };
    assert_eq!(got, id1);
    assert_eq!(reply.body, Reply::value(json!(1)).body(&id1));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    a.done().await.unwrap();

    let id2 = a
        .commit(
            &(),
            vec![ask(json!("second"), chrono::Duration::minutes(5))],
        )
        .await
        .unwrap()
        .remove(0)
        .id;
    stop_before_save(&hub, &a, &acked).await;
    clock.advance(chrono::Duration::minutes(15));
    let a = lane(&hub, "a").await;
    a.wait().await.unwrap();
    assert_eq!(
        a.cause().await.unwrap(),
        Some(Cause::Answer {
            ask: id2.clone(),
            answer: Answer::NoAnswer { id: id2 },
        })
    );
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    server.abort();
}

/// Point 2: recreating the watched unit's bucket and writing a new value at revision 1
/// while the lane is stopped must be reported on restart, not skipped as the same revision.
#[tokio::test]
async fn a_watch_sees_a_change_at_the_same_revision_after_bucket_recreation() {
    let (hub, _) = MemoryHub::scripted();
    let other = hub.connect("other");
    let name = "doc.other.seen";
    let first = other.doc_create(name, json!("A")).await.unwrap();
    assert_eq!(first, Revision(1));

    let a = lane(&hub, "a").await;
    let watch = Effect::Watch {
        tag: "t".into(),
        doc: name.into(),
    };
    a.commit(&(), vec![watch]).await.unwrap();
    a.wait().await.unwrap();
    let Some(Cause::Changed { doc, .. }) = a.cause().await.unwrap() else {
        panic!("expected initial value A");
    };
    assert_eq!((doc.revision, doc.value), (Revision(1), json!("A")));
    a.done().await.unwrap();
    drop(a);

    hub.remake_stream("KV_doc_other");
    let second = other.doc_create(name, json!("B")).await.unwrap();
    assert_eq!(second, Revision(1));

    let a = lane(&hub, "a").await;
    let mut waiting = Box::pin(a.wait());
    assert!(
        matches!(futures::poll!(&mut waiting), Poll::Ready(Ok(()))),
        "watch skipped value B at revision 1 after bucket recreation"
    );
    let Some(Cause::Changed { doc, .. }) = a.cause().await.unwrap() else {
        panic!("expected new value B");
    };
    assert_eq!((doc.revision, doc.value), (Revision(1), json!("B")));
    a.done().await.unwrap();

    assert!(futures::poll!(Box::pin(a.wait())).is_pending());
    let a = lane(&hub, "a").await;
    assert!(futures::poll!(Box::pin(a.wait())).is_pending());
}

/// A clock that pauses once when armed so a concurrent step can close, sweep, and reuse a lane
/// after `wait()` has received an answer and passed its `more.notified()` check.
struct GateClock {
    inner: Arc<dyn Clock>,
    armed: AtomicBool,
    paused: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    resume: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

#[async_trait]
impl Clock for GateClock {
    fn now(&self) -> Time {
        if self.armed.swap(false, Ordering::SeqCst) {
            if let Some(tx) = self.paused.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.resume.lock().unwrap().take() {
                let _ = rx.recv();
            }
        }
        self.inner.now()
    }

    async fn until(&self, at: Time) {
        self.inner.until(at).await;
    }
}

struct PausedClockHub {
    inner: MemoryClient,
    clock: Arc<GateClock>,
}

#[async_trait]
impl Hub for PausedClockHub {
    fn identity(&self) -> &str {
        self.inner.identity()
    }
    fn host(&self) -> Option<&str> {
        self.inner.host()
    }
    fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }
    async fn publish(&self, event: Draft) -> Result<SendReceipt> {
        self.inner.publish(event).await
    }
    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        self.inner.send_note(seat, note).await
    }
    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        self.inner.send_note_to(seat, note).await
    }
    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        self.inner.request(request, until).await
    }
    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        self.inner.requests(unit).await
    }
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.inner.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.inner.answer(request, body).await
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.inner.consume(durable, filters).await
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.inner.fetch(id).await
    }
    async fn stream_state(&self, of: &str) -> Result<StreamState> {
        self.inner.stream_state(of).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.inner.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.inner.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.inner.doc_get_at(name, revision).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.inner.doc_create(name, value).await
    }
    async fn doc_create_new(&self, name: &str, value: Value) -> Result<Revision> {
        self.inner.doc_create_new(name, value).await
    }
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.inner.doc_update(name, value, revision).await
    }
    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.inner.doc_delete(name, revision).await
    }
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.inner.doc_watch(name).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.inner.doc_keys(prefix).await
    }
}

/// Point 3: a reply for ask A received just before the lane is closed, swept, and reused for
/// ask B must not match B's reset local number and store A's reply under B's ID.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_from_a_closed_and_swept_lane_does_not_answer_the_next_ask() {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.other.work", &["worker"]);
    let other = hub.connect("other");
    let mut requests = other.requests("other").await.unwrap();

    let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let gate_clock = Arc::new(GateClock {
        inner: Arc::new(clock.clone()),
        armed: AtomicBool::new(false),
        paused: Mutex::new(Some(paused_tx)),
        resume: Mutex::new(Some(resume_rx)),
    });
    let worker = Arc::new(PausedClockHub {
        inner: hub.connect("worker"),
        clock: gate_clock.clone(),
    });
    let a = Arc::new(Lane::open(worker.clone(), "worker", "a").await.unwrap());

    let ask_a = Effect::Ask {
        request: Draft::new("req.other.work", json!("A")),
        until: clock.now() + chrono::Duration::minutes(1),
    };
    let id_a = a.commit(&(), vec![ask_a]).await.unwrap().remove(0).id;

    let waiting = tokio::spawn({
        let a = a.clone();
        async move { a.wait().await }
    });

    let first = requests.next().await.unwrap().unwrap();
    let req_a = first.message.as_ref().unwrap();
    assert_eq!(req_a.env.id, id_a);

    // Pause `wait()` after it receives reply A and passes `more.notified()`, before writing.
    gate_clock.armed.store(true, Ordering::SeqCst);
    other
        .answer(req_a, Reply::value(json!("reply-A")).body(&id_a))
        .await
        .unwrap();
    first.ack().await.unwrap();
    paused_rx.await.unwrap();

    // Close and sweep the empty lane, then commit ask B (number 1 in the new epoch).
    a.close().await.unwrap();
    assert!(lanes(&*worker, "worker").await.unwrap().is_empty());
    let ask_b = Effect::Ask {
        request: Draft::new("req.other.work", json!("B")),
        until: clock.now() + chrono::Duration::minutes(1),
    };
    let id_b = a.commit(&(), vec![ask_b]).await.unwrap().remove(0).id;
    assert_ne!(id_a, id_b);

    // Answer ask B once `wait()` loops around and sends it.
    let answer_b = tokio::spawn({
        let id_b = id_b.clone();
        async move {
            let second = requests.next().await.unwrap().unwrap();
            let req_b = second.message.as_ref().unwrap();
            assert_eq!(req_b.env.id, id_b);
            other
                .answer(req_b, Reply::value(json!("reply-B")).body(&id_b))
                .await
                .unwrap();
            second.ack().await.unwrap();
        }
    });

    resume_tx.send(()).unwrap();
    waiting.await.unwrap().unwrap();

    let Some(Cause::Answer {
        ask,
        answer: Answer::Reply(reply),
    }) = a.cause().await.unwrap()
    else {
        panic!("expected reply to ask B");
    };
    assert_eq!(ask, id_b);
    assert_eq!(
        reply.body,
        Reply::value(json!("reply-B")).body(&id_b),
        "ask A's reply crossed into ask B"
    );
    answer_b.await.unwrap();
}

/// Point 4: committing a value that serializes to JSON `null` must be preserved rather than
/// falling back to `S::default()`.
#[tokio::test]
async fn a_committed_null_state_is_not_replaced_by_the_default() {
    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    struct NonNullDefault(Option<u32>);

    impl Default for NonNullDefault {
        fn default() -> Self {
            Self(Some(1))
        }
    }

    let (hub, _) = MemoryHub::scripted();
    let a = lane(&hub, "a").await;
    assert_eq!(
        a.state::<NonNullDefault>().unwrap(),
        NonNullDefault(Some(1))
    );

    // Taking a message without committing still leaves the state uninitialized.
    let sent = hub
        .connect("feed")
        .publish(Draft::new("evt.feed.go", Value::Null))
        .await
        .unwrap();
    let msg = hub.connect("feed").fetch(&sent.id).await.unwrap().unwrap();
    assert!(a.take(&msg).await.unwrap());
    assert_eq!(
        a.state::<NonNullDefault>().unwrap(),
        NonNullDefault(Some(1))
    );
    let a = lane(&hub, "a").await;
    assert_eq!(
        a.state::<NonNullDefault>().unwrap(),
        NonNullDefault(Some(1))
    );

    // Committing `None` (JSON `null`) must read back as `None`, before and after restart.
    a.commit(&NonNullDefault(None), vec![]).await.unwrap();
    assert_eq!(a.state::<NonNullDefault>().unwrap(), NonNullDefault(None));
    let a = lane(&hub, "a").await;
    assert_eq!(a.state::<NonNullDefault>().unwrap(), NonNullDefault(None));

    // Closing and finishing the entry resets state back to the default.
    a.close().await.unwrap();
    a.done().await.unwrap();
    assert_eq!(
        a.state::<NonNullDefault>().unwrap(),
        NonNullDefault(Some(1))
    );
}
