//! An answer that comes later does not hold the service, and is not kept for ever.
use super::*;
use hgl_ai_kit::{Answer, Delivery, HubError, Running, hub::Acker};
use tokio::sync::watch;

const KEPT: &str = "doc.forge.refreshed.";

/// The service as the adaptor runs it, with the worker that answers.
struct Served {
    running: Running,
    work: JoinHandle<()>,
}

impl Served {
    async fn new(rig: &Rig) -> Self {
        let ingress = rig.ingress.clone();
        let work = tokio::spawn(later::work(ingress.clone()));
        let hub = Arc::new(later::LaterHub::new(ingress.clone()));
        let now = hub.clock().now();
        let running = Service::new(ROLE, "test", hub)
            .boot(now, None)
            .started(now)
            .ways(&["read"])
            .start(read::Reader(ingress))
            .await
            .unwrap();
        Self { running, work }
    }

    async fn stop(self) {
        self.running.stop().await.unwrap();
        self.work.abort();
        assert!(self.work.await.unwrap_err().is_cancelled());
    }
}

async fn rig() -> Rig {
    let rig = Rig::new().await;
    rig.bus
        .only(risk::Kind::Risk.request(), &["lander", "coordinator"]);
    rig.bus.only("req.forge.health", &["operator"]);
    rig.idle().await;
    rig
}

/// Ask over the hub, until a minute from now.
fn sent(rig: &Rig, who: &str, id: &str) -> JoinHandle<Message> {
    let hub = rig.bus.connect(who);
    let about = rig.request(id, HEAD, Value::Null).env.about.unwrap();
    let ask = Draft::new(risk::Kind::Risk.request(), json!({"visit":{"by":"opened"}}));
    let ask = ask.about(about).id(id);
    tokio::spawn(async move {
        let until = hub.clock().now() + chrono::Duration::minutes(1);
        match hub.request(ask, until).await.unwrap() {
            Answer::Reply(reply) => *reply,
            other => panic!("{other:?}"),
        }
    })
}

#[tokio::test(start_paused = true)]
async fn the_service_goes_on_while_the_forge_is_read_and_one_attempt_answers_two() {
    let rig = rig().await;
    let served = Served::new(&rig).await;
    // An attempt is under way, so both wait for the next one.
    let begin = rig.bus.gate(&format!("put:{DOC}"));
    rig.ingress.docs.risk.read_asked("alpha", 40, "first");
    begin.reached().await;
    let asks = [("lander", "ask-1"), ("coordinator", "ask-2")];
    let asks = asks.map(|(who, id)| sent(&rig, who, id));
    // The second is heard while the first waits, and so is another request.
    rig.ingress.docs.risk.asked(2).await;
    let operator = rig.bus.connect("operator");
    let until = operator.clock().now() + chrono::Duration::minutes(1);
    let health = Draft::new("req.forge.health", json!({}));
    let health = operator.request(health, until).await.unwrap();
    assert!(matches!(health, Answer::Reply(_)));
    assert!(asks.iter().all(|ask| !ask.is_finished()));
    begin.open();
    let [one, two] = asks;
    let (one, two) = (one.await.unwrap(), two.await.unwrap());
    for reply in [&one, &two] {
        assert_eq!(reply.body["state"], "done", "{}", reply.body);
    }
    assert_eq!(one.body["value"], two.body["value"]);
    let doc = rig.doc().await.unwrap();
    assert_eq!(one.body["value"]["revision"], doc.revision.0);
    let asks = &doc.value["read"]["refresh"]["asks"];
    assert_eq!(asks.as_array().unwrap().len(), 2);
    served.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_request_that_a_stop_left_unanswered_is_answered_after_the_start() {
    let rig = rig().await;
    let served = Served::new(&rig).await;
    let begin = rig.bus.gate(&format!("put:{DOC}"));
    rig.ingress.docs.risk.read_asked("alpha", 40, "first");
    begin.reached().await;
    let ask = sent(&rig, "lander", "ask-1");
    rig.ingress.docs.risk.asked(1).await;
    served.stop().await;
    assert!(!ask.is_finished());
    let rig = rig.restarted().await;
    let served = Served::new(&rig).await;
    let reply = ask.await.unwrap();
    assert_eq!(reply.body["state"], "done", "{}", reply.body);
    served.stop().await;
}

/// Counts the acknowledgements.
struct Counted(Arc<watch::Sender<usize>>);

#[async_trait::async_trait]
impl Acker for Counted {
    async fn ack(&self) -> std::result::Result<(), HubError> {
        self.0.send_modify(|count| *count += 1);
        Ok(())
    }
    async fn nak(&self, _: Duration) -> std::result::Result<(), HubError> {
        panic!("it is not returned")
    }
    async fn term(&self) -> std::result::Result<(), HubError> {
        panic!("it is not terminated")
    }
    async fn in_progress(&self) -> std::result::Result<(), HubError> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_given_again_while_it_is_open_asks_for_no_other_read() {
    let rig = rig().await;
    let work = tokio::spawn(later::work(rig.ingress.clone()));
    let begin = rig.bus.gate(&format!("put:{DOC}"));
    rig.ingress.docs.risk.read_asked("alpha", 40, "first");
    begin.reached().await;
    let msg = rig.request("ask-1", HEAD, json!({"by":"opened"}));
    let count = Arc::new(watch::Sender::new(0));
    // As the kit does with each delivery of the one record.
    for delivered in 1..=3 {
        let acker = Box::new(Counted(count.clone()));
        let d = Delivery::new(
            risk::Kind::Risk.request().into(),
            Ok(msg.clone()),
            delivered,
            acker,
        );
        let d = later::wrapped(&rig.ingress, d);
        assert_eq!(rig.ask(&msg).await.state, ReplyState::Accepted);
        d.ack().await.unwrap();
    }
    assert_eq!(*count.borrow(), 0);
    begin.open();
    count.subscribe().wait_for(|n| *n == 3).await.unwrap();
    rig.idle().await;
    let doc = rig.doc().await.unwrap();
    assert_eq!(doc.value["read"]["refresh"]["asks"], json!(["ask-1"]));
    let hub = rig.bus.connect(ROLE);
    let kept = hub.doc_get(&format!("{KEPT}ask-1")).await.unwrap().unwrap();
    // No later attempt has moved the document from what the answer names.
    assert_eq!(kept.value["reply"]["value"]["revision"], doc.revision.0);
    work.abort();
}

#[tokio::test(start_paused = true)]
async fn answer_once_passes_through_both_hubs_except_for_a_held_request() {
    use futures::StreamExt;

    let rig = rig().await;
    let faults = Arc::new(FailReads::new(rig.ingress.hub.clone()));
    let ingress = service_on(faults, &rig.world);
    risk::load(&ingress).await.unwrap();
    let wrapped = later::LaterHub::new(ingress.clone());
    let asking = sent(&rig, "lander", "ask-1");
    let mut requests = wrapped.requests(ROLE).await.unwrap();
    let delivery = requests.next().await.unwrap().unwrap();
    let msg = delivery.message.as_ref().unwrap().clone();
    assert_eq!(
        risk::answer(&ingress, ingress.hub.as_ref(), &msg)
            .await
            .state,
        ReplyState::Accepted
    );
    let body = hgl_ai_kit::Reply::value(json!("forwarded")).body("ask-1");
    wrapped.answer_once(&msg, body.clone()).await.unwrap();
    assert!(rig.bus.replies().is_empty());

    drop(delivery);
    drop(requests);
    wrapped.answer_once(&msg, body.clone()).await.unwrap();
    assert_eq!(asking.await.unwrap().body, body);
}

#[tokio::test(start_paused = true)]
async fn doc_keys_from_passes_through_both_hubs_without_a_whole_listing() {
    let rig = rig().await;
    let faults = Arc::new(FailReads::new(rig.ingress.hub.clone()));
    let ingress = service_on(faults.clone(), &rig.world);
    let wrapped = later::LaterHub::new(ingress.clone());
    for suffix in ["a", "b", "c"] {
        let key = format!("doc.forge.paged.{suffix}");
        ingress.hub.doc_create(&key, json!({})).await.unwrap();
    }

    let part = wrapped
        .doc_keys_from("doc.forge.paged.", Some("doc.forge.paged.b"))
        .await
        .unwrap();
    assert_eq!(part.names, ["doc.forge.paged.b", "doc.forge.paged.c"]);
    assert!(faults.listings.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_answer_is_removed_once_its_time_has_passed() {
    let rig = rig().await;
    let hub = rig.bus.connect(ROLE);
    // From before the start: one with no time, one that is over, one that is not.
    let now = hub.clock().now();
    let hour = chrono::Duration::hours(1);
    for (id, until) in [
        ("none", Value::Null),
        ("over", json!(now - hour)),
        ("open", json!(now + hour)),
    ] {
        let doc = json!({"bound":"b","reply":{"state":"done"},"until":until});
        hub.doc_create(&format!("{KEPT}{id}"), doc).await.unwrap();
    }
    let served = Served::new(&rig).await;
    for id in ["none", "over"] {
        gone(&rig, id).await;
    }
    let reply = sent(&rig, "lander", "ask-1").await.unwrap();
    assert_eq!(reply.body["state"], "done", "{}", reply.body);
    let kept = hub.doc_keys(KEPT).await.unwrap();
    assert_eq!(kept, ["ask-1", "open"].map(|id| format!("{KEPT}{id}")));
    rig.clock.advance(chrono::Duration::minutes(2));
    gone(&rig, "ask-1").await;
    // Given again now, it is late and nothing is read.
    let calls = rig.world(|w| w.calls.len());
    let mut again = rig.request("ask-1", HEAD, json!({"by":"opened"}));
    again.env.until = Some(now + chrono::Duration::minutes(1));
    assert_eq!(rig.ask(&again).await.state, ReplyState::Refused);
    assert_eq!(rig.world(|w| w.calls.len()), calls);
    let kept = hub.doc_keys(KEPT).await.unwrap();
    assert_eq!(kept, [format!("{KEPT}open")]);
    rig.clock.advance(hour);
    gone(&rig, "open").await;
    served.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_removal_is_tried_again_after_the_wait_that_the_host_file_has_then() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.toml");
    let wait = |s: u32| host_file(&file, &format!("[forge.risk]\nkept_retry_s={s}\n"));
    let rig = Rig::new().await;
    let mut ingress = service(&rig.bus, &rig.world);
    let service = Arc::get_mut(&mut ingress).unwrap();
    service.docs = risk::Documents::new(&service.repos, Figures::default(), Some(file.clone()));
    let hub = rig.bus.connect(ROLE);
    let clock = hub.clock();
    let key = format!("{KEPT}over");
    let doc = json!({"bound":"b","reply":{"state":"done"},"until":null});
    hub.doc_create(&key, doc).await.unwrap();
    let there = async || hub.doc_get(&key).await.unwrap().is_some();
    let pass = async |s: i64| {
        rig.clock.advance(chrono::Duration::seconds(s));
        ingress.later.idle(clock.now()).await;
    };

    wait(7);
    rig.bus.cut(&key, 0);
    let begin = rig.bus.gate(&format!("get:{key}"));
    let work = tokio::spawn(later::work(ingress.clone()));
    begin.reached().await;
    begin.open();
    ingress.later.idle(clock.now()).await;
    // The next failure goes by the new figure, with no restart.
    wait(50);
    rig.bus.cut(&key, 0);
    pass(7).await;
    pass(49).await;
    assert!(there().await);
    pass(1).await;
    assert!(!there().await);
    work.abort();
}

/// Once this answer is not there.
async fn gone(rig: &Rig, id: &str) {
    use futures::StreamExt;
    let hub = rig.bus.connect(ROLE);
    let key = format!("{KEPT}{id}");
    let mut watch = hub.doc_watch(&key).await.unwrap();
    while hub.doc_get(&key).await.unwrap().is_some() {
        watch.next().await.unwrap().unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn nothing_ends_well_under_a_fence_that_the_attempt_began_after() {
    // The fence comes before the attempt's `refreshing`, and after its result.
    for written in [false, true] {
        let rig = Rig::new().await;
        rig.idle().await;
        let point = if written { "wrote" } else { "put" };
        let begin = rig.bus.gate(&format!("{point}:{DOC}"));
        let hub = rig.bus.connect(ROLE);
        let risk = &rig.ingress.docs.risk;
        let msg = rig.request("ask-1", HEAD, json!({"by":"opened"}));
        let (reply, under) = tokio::join!(rig.ask(&msg), async {
            begin.reached().await;
            let held = if written {
                let commit = rig.bus.gate(&format!("{point}:{DOC}"));
                begin.open();
                commit.reached().await;
                commit
            } else {
                begin
            };
            let pull = risk::Subject::Pull(40);
            let fence = risk.before(&hub, "alpha", pull, &[]).await.unwrap();
            let mut waits = risk.waits.subscribe();
            held.open();
            // The attempt is over, and the worker can do nothing.
            waits.changed().await.unwrap();
            let under = rig.doc().await.unwrap();
            assert_eq!(under.value["state"], "refreshing", "{written}");
            drop(fence);
            under
        });
        assert_eq!(reply.state, ReplyState::Done, "{written}");
        let doc = rig.doc().await.unwrap();
        assert!(doc.revision > under.revision, "{written}");
        assert_eq!(reply.value.unwrap()["revision"], doc.revision.0);
        assert_eq!(doc.value["read"]["refresh"]["asks"], json!(["ask-1"]));
    }
}

#[tokio::test(start_paused = true)]
async fn a_refresh_lookup_releases_the_handler_at_expiry() {
    let rig = rig().await;
    let hub = FailReads::new(rig.ingress.hub.clone());
    let key = format!("{KEPT}ask-1");
    hub.reads.lock().unwrap().extend([key.clone(), key]);
    let mut msg = rig.request("ask-1", HEAD, json!({"by":"opened"}));
    msg.env.until = Some(hub.clock().now() + chrono::Duration::seconds(1));
    let mut answer = std::pin::pin!(risk::answer(&rig.ingress, &hub, &msg));
    assert!(futures::poll!(answer.as_mut()).is_pending());
    rig.clock.advance(chrono::Duration::seconds(1));
    let reply = futures::poll!(answer.as_mut());
    assert!(matches!(reply, std::task::Poll::Ready(r) if r.state == ReplyState::Refused));
}

#[tokio::test(start_paused = true)]
async fn a_lost_create_reply_still_schedules_removal_after_the_startup_sweep() {
    let rig = rig().await;
    let mut hub = FailReads::new(rig.ingress.hub.clone());
    let key = "doc.forge.refreshed.ask-1";
    hub.lose_create = Some(key.into());
    // Run the initial sweep before this answer exists.
    let mut work = std::pin::pin!(later::work(rig.ingress.clone()));
    assert!(futures::poll!(work.as_mut()).is_pending());
    let mut msg = rig.request("ask-1", HEAD, json!({"by":"opened"}));
    msg.env.until = Some(hub.clock().now() + chrono::Duration::minutes(1));
    let (reply, ()) = tokio::join!(risk::answer(&rig.ingress, &hub, &msg), async {
        hub.failed.notified().await;
        rig.clock.advance(chrono::Duration::seconds(1));
    });
    assert_eq!(reply.state, ReplyState::Done);
    assert!(hub.doc_get(key).await.unwrap().is_some());
    rig.clock.advance(chrono::Duration::minutes(1));
    assert!(futures::poll!(work.as_mut()).is_pending());
    assert!(hub.doc_get(key).await.unwrap().is_none());
}
