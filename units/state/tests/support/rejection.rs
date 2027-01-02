//! A connected JetStream operation can be rejected as Invalid. MemoryHub's
//! cut models a disconnect, so delegate everything except one chosen call.
use futures::StreamExt;
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Doc, Draft, Hub, HubError, KeyPart, Message, Place, Revision,
    Revisions, Seat, SendReceipt, Time, hub::Result,
};
use hgl_ai_state::Projector;
use serde_json::Value;
use std::sync::{Arc, Mutex};

/// What was read and answered, in order.
pub type Log = Arc<Mutex<Vec<String>>>;

pub struct RejectOnce {
    hub: Arc<dyn Hub>,
    point: Mutex<Option<String>>,
    reads: Log,
    removal: Mutex<Option<(String, Arc<Held>)>>,
    write: Mutex<Option<(String, Arc<Held>)>>,
    text: Mutex<Option<(String, Arc<Held>)>>,
    read: Mutex<Option<(String, Arc<Held>)>>,
    answer: Mutex<Option<(String, Arc<Held>)>>,
    consumer: Mutex<Option<(String, Arc<Held>)>>,
    requests: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    watch: Mutex<Option<(String, tokio::sync::oneshot::Receiver<()>)>>,
    always: Mutex<Option<String>>,
    part: Mutex<Option<(usize, bool)>>,
    /// The next write of this document is made, and its answer lost.
    unanswered: Mutex<Option<String>>,
    /// Who answers here, the log that is told of it, and whose folds are counted there.
    answers: Mutex<Option<(&'static str, Log, Projector)>>,
    /// Whether requests are taken here.
    takes: tokio::sync::watch::Sender<bool>,
}

/// A call that is held until it is let go.
#[derive(Default)]
pub struct Held {
    pub reached: tokio::sync::Notify,
    pub open: tokio::sync::Notify,
}

impl RejectOnce {
    pub fn new(hub: Arc<dyn Hub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            point: Mutex::default(),
            reads: Arc::default(),
            removal: Mutex::default(),
            consumer: Mutex::default(),
            requests: Mutex::default(),
            write: Mutex::default(),
            watch: Mutex::default(),
            text: Mutex::default(),
            read: Mutex::default(),
            answer: Mutex::default(),
            always: Mutex::default(),
            part: Mutex::default(),
            unanswered: Mutex::default(),
            answers: Mutex::default(),
            takes: tokio::sync::watch::Sender::new(true),
        })
    }

    /// The reads of this connection, for others to write in between.
    pub fn log(&self) -> Log {
        self.reads.clone()
    }

    /// Write into `log` each health answer of this connection, as `name: DETAIL`, after
    /// `folds N` with how many events `of` has folded by then. And each picture that it has
    /// saved, as `name: saved`.
    pub fn tell_answers(&self, name: &'static str, log: Log, of: Projector) {
        *self.answers.lock().unwrap() = Some((name, log, of));
    }

    /// Inject an error into the next request stream on signal.
    pub fn fail_requests(&self) -> tokio::sync::oneshot::Sender<()> {
        let (send, receive) = tokio::sync::oneshot::channel();
        *self.requests.lock().unwrap() = Some(receive);
        send
    }

    /// Take no request here until it is told so, and leave them to others.
    pub fn take_requests(&self, takes: bool) {
        self.takes.send_replace(takes);
    }

    /// The next watch of the document `name` fails on signal.
    pub fn fail_watch(&self, name: &str) -> tokio::sync::oneshot::Sender<()> {
        let (send, receive) = tokio::sync::oneshot::channel();
        *self.watch.lock().unwrap() = Some((name.into(), receive));
        send
    }

    fn told_saved(&self, name: &str, saving: bool) {
        if name.starts_with("doc.state.picture.head.")
            && !saving
            && let Some((who, log, _)) = &*self.answers.lock().unwrap()
        {
            log.lock().unwrap().push(format!("{who}: saved"));
        }
    }

    fn told_answer(&self, body: &Value) {
        if let Some((name, log, of)) = &*self.answers.lock().unwrap() {
            let checks = body["value"]["checks"].as_array().into_iter().flatten();
            let picture = checks.filter(|check| check["name"] == "picture");
            let told =
                picture.map(|check| format!("{name}: {}", check["detail"].as_str().unwrap()));
            let mut log = log.lock().unwrap();
            log.push(format!("folds {}", of.folds()));
            log.extend(told);
        }
    }

    fn check_list(&self, prefix: &str) -> Result<()> {
        self.reads.lock().unwrap().push(format!("list:{prefix}"));
        if self.check(&format!("listing timeout:{prefix}")).is_err() {
            return Err(HubError::Unreachable {
                url: "memory".into(),
                reason: "opening the listing timed out".into(),
            });
        }
        self.check(prefix)
    }

    pub fn hold_consumer(&self, durable: &str) -> Arc<Held> {
        let held = Arc::<Held>::default();
        *self.consumer.lock().unwrap() = Some((durable.into(), held.clone()));
        held
    }

    /// Hold the next removal of the document `name`.
    pub fn hold_removal(&self, name: &str) -> Arc<Held> {
        let held = Arc::<Held>::default();
        *self.removal.lock().unwrap() = Some((name.into(), held.clone()));
        held
    }

    /// Hold the next write of the document `name`.
    pub fn hold_write(&self, name: &str) -> Arc<Held> {
        let held = Arc::<Held>::default();
        *self.write.lock().unwrap() = Some((name.into(), held.clone()));
        held
    }

    /// As [`Self::hold_write`], for a slot `name` of a saved picture: the next text in it.
    pub fn hold_text(&self, name: &str) -> Arc<Held> {
        let held = Arc::<Held>::default();
        *self.text.lock().unwrap() = Some((name.into(), held.clone()));
        held
    }

    /// Hold the next read of the document `name`.
    pub fn hold_read(&self, name: &str) -> Arc<Held> {
        let held = Arc::<Held>::default();
        *self.read.lock().unwrap() = Some((name.into(), held.clone()));
        held
    }

    /// Hold the answer to the making of the document `name`, which is there by then.
    pub fn hold_answer(&self, name: &str) -> Arc<Held> {
        let held = Arc::<Held>::default();
        *self.answer.lock().unwrap() = Some((name.into(), held.clone()));
        held
    }

    async fn wait(&self, of: &Mutex<Option<(String, Arc<Held>)>>, name: &str) {
        let held = of.lock().unwrap().take_if(|(of, _)| of == name);
        if let Some((_, held)) = held {
            held.reached.notify_one();
            held.open.notified().await;
        }
    }

    pub fn lose_answer(&self, name: &str) {
        *self.unanswered.lock().unwrap() = Some(name.into());
    }

    pub fn arm(&self, point: &str) {
        *self.point.lock().unwrap() = Some(point.into());
    }

    /// As [`Self::arm`], for every call until this is given none.
    pub fn refuse(&self, point: Option<&str>) {
        *self.always.lock().unwrap() = point.map(Into::into);
    }

    /// Fail the write of one part of a saved picture, after `n` more of them. With
    /// `written` only its answer is lost.
    pub fn fail_part(&self, n: usize, written: bool) {
        *self.part.lock().unwrap() = Some((n, written));
    }

    pub fn part_failed(&self) -> bool {
        self.part.lock().unwrap().is_none()
    }

    /// Some: the write of `name` fails, and whether it is written.
    fn fails(&self, name: &str) -> Option<bool> {
        let part = name.strip_prefix("doc.state.picture.")?;
        if part.starts_with("head.") || part == "folds" {
            return None;
        }
        let mut next = self.part.lock().unwrap();
        let (n, written) = (*next)?;
        *next = n.checked_sub(1).map(|n| (n, written));
        (n == 0).then_some(written)
    }

    pub fn fired(&self) -> bool {
        self.point.lock().unwrap().is_none()
    }

    /// The names of the documents read since the last call. Among them, in order:
    /// `consume:<durable>` as it is opened, `given` for each delivery of it and
    /// `publish:<kind>`, `list:<prefix>`, and `at:<name>` for one at a revision.
    pub fn take_reads(&self) -> Vec<String> {
        std::mem::take(&mut self.reads.lock().unwrap())
    }

    fn check(&self, key: &str) -> Result<()> {
        let mut point = self.point.lock().unwrap();
        let once = point.as_deref() == Some(key);
        if once {
            *point = None;
        }
        if once || self.always.lock().unwrap().as_deref() == Some(key) {
            return Err(HubError::Invalid(format!("operation rejected on {key}")));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Hub for RejectOnce {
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
        let point = format!("publish:{}", event.kind);
        self.reads.lock().unwrap().push(point);
        self.hub.publish(event).await
    }
    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        self.hub.send_note(seat, note).await
    }
    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        self.hub.send_note_to(seat, note).await
    }
    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        let request = if self.check("assign request id").is_err() {
            request.id("assigned")
        } else {
            request
        };
        let answer = self.hub.request(request, until).await?;
        self.check("reply reader")?;
        Ok(answer)
    }
    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        let requests = self.hub.requests(unit).await?;
        let state = (requests, self.takes.subscribe());
        let requests = futures::stream::unfold(state, |(mut requests, mut takes)| async move {
            loop {
                takes.wait_for(|takes| *takes).await.ok()?;
                tokio::select! {
                    biased;
                    _ = takes.changed() => {}
                    request = requests.next() => return Some((request?, (requests, takes))),
                }
            }
        })
        .boxed();
        let Some(signal) = self.requests.lock().unwrap().take() else {
            return Ok(requests);
        };
        let failure = futures::stream::once(async move {
            signal.await.unwrap();
            Err(HubError::Invalid("lost request stream".into()))
        });
        Ok(futures::stream::select(requests, failure).boxed())
    }
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        self.hub.pass(request, host).await
    }
    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.told_answer(&body);
        self.hub.answer(request, body).await
    }
    async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
        self.told_answer(&body);
        self.hub.answer_once(request, body).await
    }
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.wait(&self.consumer, durable).await;
        let point = format!("consume:{durable}");
        self.check(&point)?;
        let deliveries = self.hub.consume(durable, filters).await?;
        self.reads.lock().unwrap().push(point);
        let reads = self.reads.clone();
        let given = move |_: &_| reads.lock().unwrap().push("given".into());
        Ok(deliveries.inspect(given).boxed())
    }
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        self.hub.fetch(id).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        self.hub.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        self.reads.lock().unwrap().push(name.into());
        self.wait(&self.read, name).await;
        self.hub.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        self.reads.lock().unwrap().push(format!("at:{name}"));
        self.hub.doc_get_at(name, revision).await
    }
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.wait(&self.write, name).await;
        let empties = value == serde_json::json!({});
        if !empties {
            self.wait(&self.text, name).await;
        }
        let fails = if empties { None } else { self.fails(name) };
        if fails != Some(false) {
            let saving = value["saving"] == true;
            let made = self.hub.doc_create(name, value).await;
            if made.is_ok() {
                self.told_saved(name, saving);
            }
            self.wait(&self.answer, name).await;
            let lost = self.unanswered.lock().unwrap().take_if(|of| of == name);
            if fails.is_none() && lost.is_none() {
                return made;
            }
        }
        Err(HubError::Invalid(format!("no answer for {name}")))
    }
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.check(name)?;
        self.wait(&self.write, name).await;
        let empties = value == serde_json::json!({});
        if !empties {
            self.wait(&self.text, name).await;
        }
        let fails = if empties { None } else { self.fails(name) };
        if fails == Some(false) {
            return Err(HubError::Invalid(format!("no answer for {name}")));
        }
        let saving = value["saving"] == true;
        let made = self.hub.doc_update(name, value, revision).await?;
        self.told_saved(name, saving);
        if fails.is_some() {
            return Err(HubError::Invalid(format!("no answer for {name}")));
        }
        let lost = self.unanswered.lock().unwrap().take_if(|of| of == name);
        match lost {
            Some(_) => Err(HubError::Unreachable {
                url: "hub".into(),
                reason: format!("writing {name}: timed out"),
            }),
            None => Ok(made),
        }
    }
    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.check(&format!("delete:{name}"))?;
        self.wait(&self.removal, name).await;
        self.hub.doc_delete(name, revision).await
    }
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        let changes = self.hub.doc_watch(name).await?;
        let cut = self.watch.lock().unwrap().take_if(|(of, _)| of == name);
        let Some((_, signal)) = cut else {
            return Ok(changes);
        };
        let failure = futures::stream::once(async move {
            signal.await.unwrap();
            Err(HubError::Invalid("lost watch".into()))
        });
        Ok(futures::stream::select(changes, failure).boxed())
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.check_list(prefix)?;
        self.hub.doc_keys(prefix).await
    }
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<KeyPart> {
        self.check_list(prefix)?;
        self.hub.doc_keys_from(prefix, from).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::{Reply, hub::memory::MemoryHub};
    use serde_json::json;

    struct PagedSpy {
        hub: Arc<dyn Hub>,
        part: KeyPart,
    }

    #[async_trait::async_trait]
    impl Hub for PagedSpy {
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
        async fn answer(&self, _request: &Message, _body: Value) -> Result<()> {
            Err(HubError::Invalid(
                "answer called instead of answer_once".into(),
            ))
        }
        async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
            self.hub.answer_once(request, body).await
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
        async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
            self.hub.doc_get(name).await
        }
        async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
            self.hub.doc_get_at(name, revision).await
        }
        async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
            self.hub.doc_create(name, value).await
        }
        async fn doc_update(
            &self,
            name: &str,
            value: Value,
            revision: Revision,
        ) -> Result<Revision> {
            self.hub.doc_update(name, value, revision).await
        }
        async fn doc_watch(&self, name: &str) -> Result<Revisions> {
            self.hub.doc_watch(name).await
        }
        async fn doc_keys(&self, _prefix: &str) -> Result<Vec<String>> {
            Err(HubError::Invalid(
                "doc_keys called instead of doc_keys_from".into(),
            ))
        }
        async fn doc_keys_from(&self, _prefix: &str, _from: Option<&str>) -> Result<KeyPart> {
            Ok(self.part.clone())
        }
    }

    #[tokio::test]
    async fn reject_once_forwards_doc_keys_from_and_answer_once_with_hooks() {
        let (bus, clock) = MemoryHub::scripted();
        bus.only("req.state.>", &["asker"]);
        let asker = bus.connect("asker");
        let expected = KeyPart {
            names: vec!["doc.state.event.00000000000000000002".into()],
            next: Some("doc.state.event.00000000000000000003".into()),
        };
        let hub = RejectOnce::new(Arc::new(PagedSpy {
            hub: Arc::new(bus.connect("state")),
            part: expected.clone(),
        }));

        hub.arm("listing timeout:doc.state.event.");
        assert!(matches!(
            hub.doc_keys_from("doc.state.event.", None).await,
            Err(HubError::Unreachable { .. })
        ));
        hub.arm("doc.state.event.");
        assert!(matches!(
            hub.doc_keys_from("doc.state.event.", None).await,
            Err(HubError::Invalid(_))
        ));
        let part = hub
            .doc_keys_from(
                "doc.state.event.",
                Some("doc.state.event.00000000000000000002"),
            )
            .await
            .unwrap();
        assert_eq!(part, expected);
        assert_eq!(
            hub.take_reads(),
            vec![
                "list:doc.state.event.",
                "list:doc.state.event.",
                "list:doc.state.event.",
            ]
        );

        let answers = Log::default();
        hub.tell_answers("writer", answers.clone(), Projector::default());
        let mut requests = hub.requests("state").await.unwrap();
        let id = "health-1";
        let first = Reply::value(json!({
            "checks": [{"name": "picture", "detail": "ready"}]
        }))
        .body(id);
        let second = Reply::value(json!({
            "checks": [{"name": "picture", "detail": "later"}]
        }))
        .body(id);
        let until = clock.now() + chrono::Duration::minutes(1);
        let (answer, delivery) = tokio::try_join!(
            asker.request(Draft::new("req.state.health", json!({})).id(id), until),
            async {
                let delivery = requests.next().await.unwrap()?;
                let req = delivery.message.as_ref().unwrap();
                hub.answer_once(req, first.clone()).await?;
                hub.answer_once(req, second).await?;
                Ok(delivery)
            }
        )
        .unwrap();
        delivery.ack().await.unwrap();
        match answer {
            Answer::Reply(reply) => assert_eq!(reply.body, first),
            other => panic!("expected reply, got {other:?}"),
        }
        assert_eq!(
            *answers.lock().unwrap(),
            vec!["folds 0", "writer: ready", "folds 0", "writer: later",]
        );
    }
}
