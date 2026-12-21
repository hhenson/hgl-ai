use hgl_ai_kit::{Message, Place, clock::parse_stamp};
use hgl_ai_lander::queue::Queue;
use serde_json::{Value, json};

fn request() -> Message {
    Message::decode(
        include_bytes!("../../../contracts/lander/req.lander.land.v1.examples/ok/coordinator.json"),
        Place::new("REQ", 1),
    )
    .unwrap()
}
fn queue() -> Queue {
    serde_json::from_str(include_str!(
        "../../../contracts/lander/doc.lander.queue.v1.examples/ok/two-asks.json"
    ))
    .unwrap()
}

#[test]
fn pending_matches_the_fold_at_a_scripted_time() {
    let queue = queue();
    queue.check("hgl-ai").unwrap();
    let expected: Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/cmd.lander.pending.v1.examples/ok/two-asks.json"
    ))
    .unwrap();
    assert_eq!(
        json!(queue.pending(parse_stamp("20261218T204000Z").unwrap())),
        expected["result"]
    );
    let at = queue.pending(parse_stamp("20261218T203000Z").unwrap());
    assert!(!at[0].overdue);
}

#[test]
fn withdrawal_matches_the_original_request_even_after_a_retry() {
    let mut q = queue();
    let drop: Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/override.lander.v1.examples/ok/drop.json"
    ))
    .unwrap();
    let item = &drop["body"]["item"];
    q.withdraw(item).unwrap();
    let mut retried = queue().asks[1].clone();
    retried.request = "land-2376-7".into();
    q.asks.push(retried);
    assert!(q.withdraw(item).is_err());
    assert_eq!(q.asks.len(), 2);
}

#[test]
fn only_the_front_begins_and_a_lost_response_freezes_it() {
    let mut q = queue();
    let mut m = request();
    let front = q.asks[0].clone();
    assert!(q.apply(&m).is_err());
    q.settle(&front, false).unwrap();
    m.env.id = "another".into();
    q.apply(&m).unwrap();
    assert_eq!(q.asks[0].revision, 5);
    assert_eq!(q.asks[0].request, front.request);
    assert_eq!(q.asks[0].asked_at, front.asked_at);
    assert!(q.begin(&front).is_err());
    assert!(q.begin(&q.asks[1].clone()).is_err());
    q.begin(&q.asks[0].clone()).unwrap();
    let active = q.asks[0].clone();
    q.settle(&active, true).unwrap();
    assert!(q.settle(&active, true).is_err());
    assert_eq!(q.asks[0].pr, 2376);
}

#[test]
fn a_push_replaces_the_ask_and_a_foreign_request_changes_nothing() {
    let mut q = queue();
    let mut m = request();
    q.settle(&q.asks[0].clone(), false).unwrap();
    m.env.id = "new-head".into();
    m.env.about.as_mut().unwrap().head = Some("b".repeat(40));
    q.apply(&m).unwrap();
    assert_eq!(q.asks.len(), 2);
    assert_eq!(q.asks[0].request, "new-head");
    let before = q.clone();
    m.env.sender = "bridge.host-a".into();
    assert!(q.apply(&m).is_err());
    m.env.sender = "coordinator".into();
    m.env.about.as_mut().unwrap().pr = None;
    assert!(q.apply(&m).is_err());
    assert_eq!(q, before);
}
