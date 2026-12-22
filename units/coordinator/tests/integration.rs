#![cfg(feature = "integration")]
//! The coordinator's EVT history on a live v3 JetStream layout: what an
//! upgraded durable was never given, and what the stream no longer holds.
use futures::StreamExt;
use hgl_ai_coordinator::read_history;
use hgl_ai_kit::{
    About, Deliveries, Draft, Hub, Message, Place, UtcClock,
    hub::{EVENTS, nats::NatsHub},
    testing::layout::{LaidOut, Layout},
};
use serde_json::Value;
use std::{fs, sync::Arc};

fn example(name: &str) -> Value {
    serde_json::from_slice(&fs::read(format!("../../contracts/{name}.json")).unwrap()).unwrap()
}

/// Publish a contract example again under a fresh ID.
async fn publish(hub: &NatsHub, name: &str, id: &str) -> u64 {
    let e = example(name);
    let mut draft = Draft::new(e["env"]["kind"].as_str().unwrap(), e["body"].clone())
        .v(e["env"]["v"].as_u64().unwrap() as u32)
        .id(id);
    if !e["env"]["about"].is_null() {
        let about: About = serde_json::from_value(e["env"]["about"].clone()).unwrap();
        draft = draft.about(about);
    }
    if let (Some(seat), Some(role)) = (e["env"]["seat"].as_str(), e["env"]["role"].as_str()) {
        draft = draft.from_seat(seat, role);
    }
    hub.publish(draft).await.unwrap().place.seq
}

async fn next(d: &mut Deliveries) -> (Message, hgl_ai_kit::Delivery) {
    let d = d.next().await.unwrap().unwrap();
    (d.message.clone().unwrap(), d)
}

const ISSUE: &str = "forge/evt.forge.issue.v1.examples/ok/closed";
const RECEIPT: &str = "roles/evt.roles.receipt.v2.examples/ok/findings";

#[tokio::test]
async fn history_shows_what_the_durable_passed_by() {
    let layout = Layout::read("../../contracts".as_ref()).unwrap();
    let live = LaidOut::start(&layout, &["coordinator", "forge", "bridge.host-a"]).await;
    let clock = || Arc::new(UtcClock);
    let hub = live.connect("coordinator", clock()).await.unwrap();
    let forge = live.connect("forge", clock()).await.unwrap();
    let bridge = live.connect("bridge.host-a", clock()).await.unwrap();
    let read = async |after, through| {
        let mut ids = Vec::new();
        let gap = read_history(&hub, after, through, 4, |m| {
            ids.push((m.place.seq, m.env.id))
        })
        .await
        .unwrap();
        (gap, ids)
    };

    // Slice 2 never took receipts. Acknowledging a later issue moves its
    // floor past a receipt it was never given, and an upgrade to the new
    // filters does not bring that receipt back.
    let slice_two = ["evt.forge.issue".to_owned()];
    let slice_three = ["evt.forge.issue".to_owned(), "evt.roles.receipt".to_owned()];
    let mut old = hub.consume("coordinator", &slice_two).await.unwrap();
    let before = publish(&forge, ISSUE, "issue-before").await;
    let skipped = publish(&bridge, RECEIPT, "skipped-receipt").await;
    let after = publish(&forge, ISSUE, "issue-after").await;
    for want in [before, after] {
        let (m, d) = next(&mut old).await;
        assert_eq!(m.place.seq, want);
        d.ack().await.unwrap();
    }
    let place = Place::new(EVENTS, skipped);
    assert!(
        hub.settled("coordinator", "coordinator", &place)
            .await
            .unwrap()
    );
    drop(old);
    let mut new = hub.consume("coordinator", &slice_three).await.unwrap();
    let last = publish(&bridge, RECEIPT, "copy-of-receipt").await;
    let (m, d) = next(&mut new).await;
    assert_eq!(m.place.seq, last);

    // The history has it, in order, before the delivery is acknowledged.
    let all = [
        (before, "issue-before".to_owned()),
        (skipped, "skipped-receipt".to_owned()),
        (after, "issue-after".to_owned()),
        (last, "copy-of-receipt".to_owned()),
    ];
    assert_eq!(read(before - 1, last).await, (None, all.to_vec()));
    assert_eq!(read(skipped, last).await, (None, all[2..].to_vec()));
    assert_eq!(read(last, last).await, (None, Vec::new()));
    d.ack().await.unwrap();

    // Once the stream drops it, the floor looks the same and the read
    // stops there.
    let evt = live.admin().get_stream(EVENTS).await.unwrap();
    assert!(evt.delete_message(skipped).await.unwrap());
    assert!(
        hub.settled("coordinator", "coordinator", &place)
            .await
            .unwrap()
    );
    assert_eq!(
        read(before - 1, last).await,
        (Some(skipped), all[..1].to_vec())
    );
    assert_eq!(read(skipped, last).await, (None, all[2..].to_vec()));
}
