//! `deploy serve` as a service manager stops it.
use super::*;
use hgl_ai_kit::{hub::Delivery, testing::layout::LaidOut};

/// `deploy serve` while it handles a tick, which waits for the tester's answer.
struct Held {
    f: Fleet,
    service: tokio::process::Child,
    /// The tick's place in its stream, and its ID.
    seq: u64,
    tick: String,
    request: Delivery,
    // Last: the others are dropped before it.
    hub: LaidOut,
}

impl Held {
    async fn start() -> Self {
        let (hub, f, mut service) = served("demo", None).await;
        let story = async {
            f.seed_builder().await;
            replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
            f.tick().await;
            let mut requests = f.hub("tester").requests("tester").await.unwrap();
            let body = example("scheduler/evt.scheduler.tick.v1.examples/ok/slot")["body"].clone();
            let tick = Draft::new("evt.scheduler.tick", body);
            let tick = f.hub("scheduler").publish(tick).await.unwrap();
            (tick, requests.next().await.unwrap().unwrap())
        };
        let (tick, request) = tokio::select! {
            status = service.wait() => panic!("deploy stopped {status:?}"),
            held = story => held,
        };
        let held = Self {
            hub,
            f,
            service,
            seq: tick.place.seq,
            tick: tick.id,
            request,
        };
        assert_eq!(held.asked().env.kind, "req.tester.again");
        assert_ne!(held.saved().await, held.tick);
        held
    }

    fn asked(&self) -> &Message {
        self.request.message.as_ref().unwrap()
    }

    /// The last tick that the service handled.
    async fn saved(&self) -> Value {
        let set = self.f.hub("deploy").doc_get(SET).await.unwrap().unwrap();
        set.value["tick"].clone()
    }

    fn sigterm(&self) {
        let pid = self.service.id().unwrap() as i32;
        // SAFETY: the child is not waited for yet, so the ID is still its own.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    }

    async fn exits_0(&mut self) {
        let status = self.service.wait().await.unwrap();
        assert_eq!(status.code(), Some(0), "{status:?}");
    }
}

#[tokio::test]
async fn at_sigterm_the_service_finishes_its_message_and_exits_0() {
    let mut held = Held::start().await;
    held.sigterm();
    let asked = held.asked();
    let answer = Reply::value(json!({"id": RUN})).body(&asked.env.id);
    held.f.hub("tester").answer(asked, answer).await.unwrap();
    held.exits_0().await;
    assert_eq!(held.saved().await, held.tick);
}

/// The tester never answers.
#[tokio::test]
async fn at_sigterm_a_message_that_is_not_done_in_time_is_there_for_the_next() {
    let mut held = Held::start().await;
    // The service reads it at the signal.
    let path = held.f.dir.path().join("host.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{text}\n[kit]\nstop_for = \"1s\"\n")).unwrap();
    held.sigterm();
    held.exits_0().await;
    assert_ne!(held.saved().await, held.tick);

    // A pull that does not wait has it.
    let events = held.hub.admin().get_stream("EVT").await.unwrap();
    let consumer: async_nats::jetstream::consumer::PullConsumer =
        events.get_consumer("deploy~deploy").await.unwrap();
    let mut now = consumer.fetch().max_messages(1).messages().await.unwrap();
    let got = now.next().await.expect("held back").unwrap();
    assert_eq!(got.info().unwrap().stream_sequence, held.seq);
}
