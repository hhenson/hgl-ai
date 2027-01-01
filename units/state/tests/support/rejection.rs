//! A connected JetStream operation can be rejected as Invalid. MemoryHub's
//! cut models a disconnect, so delegate everything except one chosen call.
use futures::StreamExt;
use hgl_ai_kit::{
    Answer, Clock, Deliveries, Doc, Draft, Hub, HubError, Message, Place, Revision, Revisions,
    Seat, SendReceipt, Time, hub::Result,
};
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
    always: Mutex<Option<String>>,
    part: Mutex<Option<(usize, bool)>>,
    /// The next write of this document is made, and its answer lost.
    unanswered: Mutex<Option<String>>,
    /// Who answers here, and the log that is told of it.
    answers: Mutex<Option<(&'static str, Log)>>,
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
            text: Mutex::default(),
            read: Mutex::default(),
            answer: Mutex::default(),
            always: Mutex::default(),
            part: Mutex::default(),
            unanswered: Mutex::default(),
            answers: Mutex::default(),
        })
    }

    /// The reads of this connection, for others to write in between.
    pub fn log(&self) -> Log {
        self.reads.clone()
    }

    /// Write into `log` each health answer of this connection, as `name: DETAIL`, and each
    /// task's document that it brings up to date, as `name: task`.
    pub fn tell_answers(&self, name: &'static str, log: Log) {
        *self.answers.lock().unwrap() = Some((name, log));
    }

    /// Inject an error into the next request stream on signal.
    pub fn fail_requests(&self) -> tokio::sync::oneshot::Sender<()> {
        let (send, receive) = tokio::sync::oneshot::channel();
        *self.requests.lock().unwrap() = Some(receive);
        send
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
        if let Some((name, log)) = &*self.answers.lock().unwrap() {
            let checks = body["value"]["checks"].as_array().into_iter().flatten();
            let picture = checks.filter(|check| check["name"] == "picture");
            let told =
                picture.map(|check| format!("{name}: {}", check["detail"].as_str().unwrap()));
            log.lock().unwrap().extend(told);
        }
        self.hub.answer(request, body).await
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
            let made = self.hub.doc_create(name, value).await;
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
        let made = self.hub.doc_update(name, value, revision).await?;
        if name.starts_with("doc.state.task.")
            && let Some((who, log)) = &*self.answers.lock().unwrap()
        {
            log.lock().unwrap().push(format!("{who}: task"));
        }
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
        self.hub.doc_watch(name).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        self.reads.lock().unwrap().push(format!("list:{prefix}"));
        if self.check(&format!("listing timeout:{prefix}")).is_err() {
            return Err(HubError::Unreachable {
                url: "memory".into(),
                reason: "opening the listing timed out".into(),
            });
        }
        self.check(prefix)?;
        self.hub.doc_keys(prefix).await
    }
}
