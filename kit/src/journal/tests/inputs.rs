//! What is too large for the lane's document: each input has one of its own, and none stays.

use futures::StreamExt as _;

use super::*;
use crate::hub::memory::{Gate, MemoryClient};

fn large(of: &str) -> Value {
    json!(of.repeat(10_000))
}

async fn inputs(worker: &MemoryClient) -> Vec<String> {
    let keys = worker.doc_keys("doc.worker.lane-input.").await;
    keys.unwrap()
}

/// An event and a note of one id and one sequence, and an answer: three inputs.
#[tokio::test]
async fn inputs_of_one_id_and_sequence_are_kept_apart() {
    let (hub, _) = MemoryHub::scripted();
    hub.grant("feed", "note.>");
    let (feed, worker) = (hub.connect("feed"), hub.connect("worker"));
    let event = Draft::new("evt.feed.go", large("event")).id("one");
    let event = feed.publish(event).await.unwrap().place;
    let note = Draft::new("note.go", large("note")).id("one");
    let note = feed.send_note_to(&desk(), note).await.unwrap().place;
    assert_eq!(event.seq, note.seq);
    let a = lane(&hub, "a").await;
    for place in [&event, &note] {
        let message = feed.read_at(place).await.unwrap().unwrap();
        assert!(a.take(&message).await.unwrap());
        assert!(!a.take(&message).await.unwrap());
    }
    assert_eq!(inputs(&worker).await.len(), 2);
    for (left, body) in [(1, large("event")), (0, large("note"))] {
        let Some(Cause::Message(m)) = a.cause().await.unwrap() else {
            panic!("no message")
        };
        assert_eq!(m.body, body);
        a.done().await.unwrap();
        assert_eq!(inputs(&worker).await.len(), left);
    }
}

/// Each write of the lane on the way of a large message, cut in its turn.
#[tokio::test]
async fn a_stop_while_an_input_is_stored_leaves_no_document() {
    for after in 0.. {
        let (hub, _) = MemoryHub::scripted();
        let (feed, worker) = (hub.connect("feed"), hub.connect("worker"));
        let go = Draft::new("evt.feed.go", large("go"));
        let sent = feed.publish(go).await.unwrap();
        let message = feed.fetch(&sent.id).await.unwrap().unwrap();
        hub.cut("doc.worker.lane.a", after);
        let taken = lane(&hub, "a").await.take(&message).await;
        let a = lane(&hub, "a").await;
        if taken.is_ok() {
            assert!(after >= 2, "the lane names the document first");
            assert_eq!(inputs(&worker).await.len(), 1);
            break;
        }
        // Nothing of it is left: not the document, nor a lane without work.
        assert_eq!(inputs(&worker).await, [""; 0]);
        assert_eq!(lanes(&worker, "worker").await.unwrap(), [""; 0]);
        assert!(a.take(&message).await.unwrap());
        let cause = a.cause().await.unwrap();
        assert_eq!(cause, Some(Cause::Message(message)));
        a.done().await.unwrap();
        assert_eq!(inputs(&worker).await, [""; 0]);
    }
}

/// A lane whose ask has a large answer, held as the answer's document is written: the lane's
/// own names it by then.
async fn answered(
    hub: &MemoryHub,
) -> (Arc<Lane>, tokio::task::JoinHandle<Result<()>>, Gate, String) {
    hub.only("req.other.work", &["worker"]);
    let (other, worker) = (hub.connect("other"), hub.connect("worker"));
    let a = Arc::new(lane(hub, "a").await);
    let ask = Effect::Ask {
        request: Draft::new("req.other.work", Value::Null),
        until: worker.clock().now() + chrono::Duration::minutes(5),
    };
    a.commit(&(), vec![ask]).await.unwrap();
    let named = hub.gate("wrote:doc.worker.lane.a");
    let waiting = tokio::spawn({
        let a = a.clone();
        async move { a.wait().await }
    });
    let d = other.requests("other").await.unwrap().next().await;
    let d = d.unwrap().unwrap();
    let request = d.message.as_ref().unwrap();
    let body = json!({ "id": request.env.id, "value": large("answer") });
    other.answer(request, body).await.unwrap();
    named.reached().await;
    let record = worker.doc_get("doc.worker.lane.a").await.unwrap().unwrap();
    let name = record.value["out"]["inputs"][0]
        .as_str()
        .unwrap()
        .to_owned();
    let create = hub.gate(&format!("create:{name}"));
    named.open();
    create.reached().await;
    (a, waiting, create, name)
}

#[tokio::test]
async fn an_answer_to_a_lane_that_closes_meanwhile_leaves_no_document() {
    let (hub, _) = MemoryHub::scripted();
    let (a, waiting, create, _) = answered(&hub).await;
    a.close().await.unwrap();
    // It still names the document.
    assert!(!a.sweep().await.unwrap());
    let worker = hub.connect("worker");
    let mut lane = worker.doc_watch("doc.worker.lane.a").await.unwrap();
    create.open();
    while !lane.next().await.unwrap().unwrap().is_deleted() {}
    assert_eq!(inputs(&worker).await, [""; 0]);
    waiting.abort();
}

#[tokio::test]
async fn a_wait_that_is_dropped_as_it_stores_an_answer_leaves_no_document() {
    let (hub, _) = MemoryHub::scripted();
    let (a, waiting, create, name) = answered(&hub).await;
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    create.open();
    // Waited for again, it is stored again.
    a.wait().await.unwrap();
    assert!(matches!(
        a.cause().await.unwrap(),
        Some(Cause::Answer {
            answer: Answer::Reply(_),
            ..
        })
    ));
    a.done().await.unwrap();
    let worker = hub.connect("worker");
    assert_eq!(inputs(&worker).await, [""; 0]);
    // A create of it that the hub gets only now is refused.
    let late = worker.doc_create_new(&name, large("answer")).await;
    assert!(matches!(late, Err(HubError::Conflict { .. })), "{late:?}");
}

/// The owner is not stopped, only late: its document reaches the hub after the next owner
/// has cleaned up.
#[tokio::test]
async fn a_document_that_comes_after_the_next_owner_is_refused() {
    let (hub, _) = MemoryHub::scripted();
    let (_old, waiting, create, _) = answered(&hub).await;
    let new = lane(&hub, "a").await;
    let worker = hub.connect("worker");
    create.open();
    let late = waiting.await.unwrap();
    assert!(matches!(late, Err(HubError::Conflict { .. })), "{late:?}");
    assert_eq!(inputs(&worker).await, [""; 0]);
    // The ask is still the lane's, with its answer.
    new.wait().await.unwrap();
    assert!(matches!(
        new.cause().await.unwrap(),
        Some(Cause::Answer {
            answer: Answer::Reply(_),
            ..
        })
    ));
    new.done().await.unwrap();
    assert_eq!(inputs(&worker).await, [""; 0]);
}

/// Its handler keeps the message in a lane, and is past it only then.
struct Keeping;

#[async_trait::async_trait]
impl crate::Unit for Keeping {
    async fn handle(&self, ctx: &crate::Ctx, m: &Message) -> crate::Handled {
        let take = async {
            Lane::open(ctx.hub.clone(), "worker", "a")
                .await?
                .take(m)
                .await
        };
        match take.await {
            Ok(_) => crate::Handled::Done,
            Err(e) => crate::Handled::Stuck(e.to_string()),
        }
    }
}

/// The hub that a handler has passes on what the journal needs.
#[tokio::test]
async fn a_handler_keeps_a_large_message_in_its_lane() {
    let (hub, clock) = MemoryHub::scripted();
    let worker = Arc::new(hub.connect("worker"));
    let mut running = crate::Service::new("worker", "v1", worker.clone())
        .boot(clock.now(), None)
        .consume(&["evt.feed.go"])
        .start(Keeping)
        .await
        .unwrap();
    let go = Draft::new("evt.feed.go", large("go"));
    hub.connect("feed").publish(go).await.unwrap();
    let status = running
        .wait(|s| s.stuck.is_some() || !s.handled.is_empty())
        .await;
    assert_eq!(status.stuck, None);
    assert_eq!(inputs(&worker).await.len(), 1);
    running.stop().await.unwrap();
}
