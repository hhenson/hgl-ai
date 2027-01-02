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

/// It is kept with what comes after it, until somebody says what became of it.
#[tokio::test]
async fn a_send_that_nothing_tells_of_holds_its_lane() {
    for (age, blind, was_sent) in [(14, false, true), (14, false, false), (2, true, false)] {
        let (hub, clock) = MemoryHub::scripted();
        if blind {
            hub.reads("worker", &["doc.worker.>".to_owned()]);
            hub.grant("worker", "note.>");
        }
        hub.cut(MADE, 0);
        let a = lane(&hub, "a").await;
        let out = vec![event(1), event(2), hand("b", "t")];
        assert!(a.commit(&1, out).await.is_err());
        days(&clock, age);
        for _ in 0..2 {
            // Nor by the next process, which finds the hold.
            let a = lane(&hub, "a").await;
            assert!(a.held().is_some());
            let Some(Effect::Publish(draft)) = a.doubt() else {
                panic!("{:?}", a.doubt())
            };
            assert_eq!(draft.body, json!(1));
            let refused = a.commit(&2, vec![]).await;
            assert!(matches!(refused, Err(HubError::Invalid(_))), "{refused:?}");
            assert_eq!(a.state::<u64>().unwrap(), 1);
        }
        assert_eq!(count(&hub, MADE), 0);
        assert_eq!(lane(&hub, "b").await.cause().await.unwrap(), None);
        let mut a = lane(&hub, "a").await;
        a.resolve(was_sent).await.unwrap();
        if a.held().is_some() {
            // The second is as old.
            a = lane(&hub, "a").await;
            let Some(Effect::Publish(draft)) = a.doubt() else {
                panic!("{:?}", a.doubt())
            };
            assert_eq!(draft.body, json!(2));
            a.resolve(false).await.unwrap();
        }
        assert_eq!((a.held(), a.doubt()), (None, None));
        let made = hub.stored().into_iter().filter(|m| m.subject == MADE);
        let made: Vec<_> = made.map(|m| m.decode().unwrap().body).collect();
        let all = [json!(1), json!(2)];
        assert_eq!(made, all[usize::from(was_sent)..]);
        let handed = lane(&hub, "b").await.cause().await.unwrap();
        assert!(handed.is_some());
        a.commit(&2, vec![]).await.unwrap();
    }
}

#[tokio::test]
async fn an_ask_past_its_time_is_not_asked_again() {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.other.work", &["worker"]);
    let a = lane(&hub, "a").await;
    let ask = Effect::Ask {
        request: Draft::new("req.other.work", Value::Null),
        until: clock.now() + chrono::Duration::minutes(5),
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

fn asks(hub: &MemoryHub) -> usize {
    let calls = hub.sent_calls();
    let of = |(subject, _): &&(String, String)| subject == "req.other.work";
    calls.iter().filter(of).count()
}

fn then_ask(clock: &ScriptedClock) -> Vec<Effect> {
    let ask = Effect::Ask {
        request: Draft::new("req.other.work", Value::Null),
        until: clock.now() + chrono::Duration::minutes(5),
    };
    vec![event(1), ask]
}

#[tokio::test]
async fn an_ask_waits_for_what_was_committed_before_it() {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.other.work", &["worker"]);
    let a = lane(&hub, "a").await;
    let mut waiting = Box::pin(a.wait());
    assert!(futures::poll!(&mut waiting).is_pending());
    let publish = hub.gate(&format!("publish:{MADE}"));
    let mut commit = Box::pin(a.commit(&(), then_ask(&clock)));
    assert!(futures::poll!(&mut commit).is_pending());
    publish.reached().await;
    assert!(futures::poll!(&mut waiting).is_pending());
    assert_eq!(asks(&hub), 0);
    publish.open();
    commit.await.unwrap();
    assert!(futures::poll!(&mut waiting).is_pending());
    assert_eq!(asks(&hub), 1);
}

/// What was committed after it does not hold it up, however long that takes.
#[tokio::test]
async fn an_ask_between_two_sends_goes_out_between_them() {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.other.work", &["worker"]);
    let a = lane(&hub, "a").await;
    let mut waiting = Box::pin(a.wait());
    assert!(futures::poll!(&mut waiting).is_pending());
    let point = format!("publish:{MADE}");
    let (before, after) = (hub.gate(&point), hub.gate(&point));
    let mut out = then_ask(&clock);
    out.push(event(2));
    let mut commit = Box::pin(a.commit(&(), out));
    assert!(futures::poll!(&mut commit).is_pending());
    before.reached().await;
    // It has seen that the ask is not due.
    assert!(futures::poll!(&mut waiting).is_pending());
    assert_eq!(asks(&hub), 0);
    before.open();
    assert!(futures::poll!(&mut commit).is_pending());
    after.reached().await;
    assert!(futures::poll!(&mut waiting).is_pending());
    assert_eq!((count(&hub, MADE), asks(&hub)), (1, 1));
    after.open();
    commit.await.unwrap();
    // The last send gives no ask its turn, so none is asked again.
    assert!(futures::poll!(&mut waiting).is_pending());
    assert_eq!((count(&hub, MADE), asks(&hub)), (2, 1));
}

/// Its time is over by then, and the step hears that only once the doubt is resolved.
#[tokio::test]
async fn an_ask_behind_a_doubt_waits_for_its_end() {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.other.work", &["worker"]);
    hub.cut(MADE, 0);
    let a = lane(&hub, "a").await;
    assert!(a.commit(&(), then_ask(&clock)).await.is_err());
    days(&clock, 14);
    let a = lane(&hub, "a").await;
    assert!(a.doubt().is_some());
    let mut waiting = Box::pin(a.wait());
    assert!(futures::poll!(&mut waiting).is_pending());
    a.resolve(true).await.unwrap();
    waiting.await.unwrap();
    let cause = a.cause().await.unwrap();
    assert!(matches!(
        cause,
        Some(Cause::Answer {
            answer: Answer::NoAnswer { .. },
            ..
        })
    ));
    assert_eq!(asks(&hub), 0);
}
