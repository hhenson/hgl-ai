//! What a lane does with what is older than the hub's memory of it.

use super::*;

fn count(hub: &MemoryHub, subject: &str) -> usize {
    let stored = hub.stored();
    stored.iter().filter(|m| m.subject == subject).count()
}

fn days(clock: &ScriptedClock, days: i64) {
    clock.advance(chrono::Duration::days(days));
}

const MADE: &str = "evt.worker.made";

#[tokio::test]
async fn past_the_duplicate_window_a_send_is_looked_for_first() {
    let (hub, clock) = MemoryHub::scripted();
    hub.grant("worker", "note.>");
    let note = Effect::Note {
        to: desk(),
        note: Draft::new("note.made", json!(1)),
    };
    // Sent, and no later write says so.
    let a = lane(&hub, "a").await;
    a.commit(&1, vec![event(1), note]).await.unwrap();
    days(&clock, 2);
    let a = lane(&hub, "a").await;
    assert_eq!((count(&hub, MADE), count(&hub, NOTE)), (1, 1));
    assert_eq!(a.held(), None);
    // Not sent.
    hub.cut(MADE, 0);
    let b = lane(&hub, "b").await;
    assert!(b.commit(&2, vec![event(2)]).await.is_err());
    assert_eq!(count(&hub, MADE), 1);
    days(&clock, 2);
    let b = lane(&hub, "b").await;
    assert_eq!((count(&hub, MADE), b.state::<u64>().unwrap()), (2, 2));
}

/// Past the age of the hub's messages, or where another one has the id: not sent, and held.
#[tokio::test]
async fn a_send_that_nothing_tells_of_holds_its_lane() {
    for (age, taken, why) in [
        (14, false, "too old to tell whether it was sent"),
        (2, true, "another message has its id"),
    ] {
        let (hub, clock) = MemoryHub::scripted();
        hub.cut(MADE, 0);
        let a = lane(&hub, "a").await;
        let draft = Draft::new(MADE, json!(1)).id("one");
        let sent = a.commit(&1, vec![Effect::Publish(draft)]).await;
        assert!(sent.is_err());
        if taken {
            let other = Draft::new("evt.feed.x", json!(1)).id("one");
            hub.connect("feed").publish(other).await.unwrap();
        }
        days(&clock, age);
        let a = lane(&hub, "a").await;
        assert!(a.held().unwrap().contains(why), "{:?}", a.held());
        // Nor by the next process, which finds the hold.
        let a = {
            drop(a);
            lane(&hub, "a").await
        };
        assert!(a.held().is_some());
        a.release().await.unwrap();
        assert_eq!(lane(&hub, "a").await.held(), None);
        assert_eq!(count(&hub, MADE), 0);
    }
}

#[tokio::test]
async fn an_ask_past_its_time_is_not_asked_again() {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.other.work", &["worker"]);
    let a = lane(&hub, "a").await;
    let ask = Effect::Ask {
        request: Draft::new("req.other.work", Value::Null),
        until: clock.now() + chrono::Duration::hours(1),
    };
    let id = a.commit(&(), vec![ask]).await.unwrap().remove(0).id;
    {
        let mut waiting = Box::pin(a.wait());
        assert!(futures::poll!(&mut waiting).is_pending());
    }
    assert_eq!(hub.sent_calls().len(), 1);
    days(&clock, 2);
    let a = lane(&hub, "a").await;
    a.wait().await.unwrap();
    let (ask, answer) = (id.clone(), Answer::NoAnswer { id });
    let cause = Some(Cause::Answer { ask, answer });
    assert_eq!(a.cause().await.unwrap(), cause);
    assert_eq!(hub.sent_calls().len(), 1);
}

/// A lane held for longer than the hub keeps a message still has its input, small or large.
#[tokio::test]
async fn a_held_message_outlives_the_hubs_own() {
    let (hub, clock) = MemoryHub::scripted();
    let (feed, worker) = (hub.connect("feed"), hub.connect("worker"));
    for size in [1, 100_000] {
        let go = Draft::new("evt.feed.go", json!("x".repeat(size)));
        let sent = feed.publish(go).await.unwrap();
        let message = feed.fetch(&sent.id).await.unwrap().unwrap();
        let a = lane(&hub, "a").await;
        assert!(a.take(&message).await.unwrap());
        a.hold("no way on").await.unwrap();
        days(&clock, 15);
        hub.remove(&sent.place);
        let a = lane(&hub, "a").await;
        let cause = a.cause().await.unwrap();
        assert_eq!(cause, Some(Cause::Message(message)));
        let inputs = async || {
            let keys = worker.doc_keys("doc.worker.lane-input.").await;
            keys.unwrap().len()
        };
        assert_eq!(inputs().await, usize::from(size > 1));
        a.done().await.unwrap();
        assert_eq!(inputs().await, 0);
    }
}
