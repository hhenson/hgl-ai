//! A start from the saved picture, counted in reads of the index.
use super::*;
use hgl_ai_kit::{Answer, Draft, Hub, Running};
use hgl_ai_state::{Shown, start_with};
use std::collections::BTreeSet;

const UP: &str = "evt.state.up";

/// The places of the index entries read since the last call.
pub(super) fn entries(hub: &rejection::RejectOnce) -> Vec<u64> {
    hub.take_reads()
        .iter()
        .filter_map(|name| name.strip_prefix("doc.state.event.")?.parse().ok())
        .collect()
}

pub(super) async fn give(bus: &MemoryHub, service: &mut Running, mut v: Value, n: usize) -> u64 {
    v["env"]["id"] = json!(format!("given-{n}"));
    let kind = v["env"]["kind"].as_str().unwrap().to_owned();
    let place = bus.inject(&kind, serde_json::to_vec(&v).unwrap());
    let done = service
        .wait(|s| s.handled.iter().any(|(p, _, _)| p == &place))
        .await;
    let handled = done.handled.iter().find(|(p, _, _)| p == &place);
    assert_eq!(handled.unwrap().2, Handled::Done, "{kind}");
    place.seq
}

fn some_events() -> Vec<Value> {
    let mut bound = example("evt.bridge.seat.v1", "bound");
    bound["body"]["host"] = json!("host-a");
    bound["body"]["binding"]["host"] = json!("host-a");
    bound["body"]["binding"]["number"] = json!(1);
    vec![
        example("evt.forge.issue.v1", "opened-with-text"),
        example("evt.forge.pr.v1", "read"),
        example("evt.bridge.host.v1", "host"),
        bound,
        example("evt.bridge.note.v1", "taken"),
        example("evt.bridge.turn.v2", "started"),
        example("evt.bridge.turn.v2", "ended"),
        example("override-record.v1", "merge-done"),
    ]
}

/// Without the two documents that the service's own `up` changes: its unit's and that
/// of the host it runs on. A service can stop before or after it folds that event.
async fn projections(c: &Ctx) -> BTreeMap<String, Value> {
    let mut all = picture(c).await;
    all.remove("doc.state.unit.state");
    all.retain(|key, doc| {
        let mut units = doc["units"].as_array().into_iter().flatten();
        !(key.starts_with("doc.state.host.") && units.any(|u| u["unit"] == "state"))
    });
    all
}

#[tokio::test]
async fn a_start_reads_only_the_events_after_the_saved_picture() {
    let (bus, c) = context();
    let saving = Projector::saving_every(5);
    let mut service = start_with(c.hub.clone(), saving).await.unwrap();
    let mut last = 0;
    for (n, v) in some_events().into_iter().enumerate() {
        last = give(&bus, &mut service, v, n).await;
    }
    service.stop().await.unwrap();
    let through = get(&c, HEAD).await["through"].as_u64().unwrap();
    assert!(through > 1 && through < last, "{through} of {last}");
    let before = projections(&c).await;
    assert!(before.contains_key("doc.state.host.host-a"));

    let counted = rejection::RejectOnce::new(c.hub.clone());
    let service = start_with(counted.clone(), Projector::default())
        .await
        .unwrap();
    let mut read = entries(&counted);
    // The start's own event can be handled by now.
    read.retain(|&seq| seq <= last);
    assert_eq!(read, (through + 1..=last).collect::<Vec<_>>());
    service.stop().await.unwrap();
    assert_eq!(before, projections(&c).await);

    // A picture of a build that folds otherwise is not used.
    let service = start_with(counted.clone(), Projector::saving_as("another", 1_000))
        .await
        .unwrap();
    let read = entries(&counted);
    assert!((1..=last).all(|seq| read.contains(&seq)), "{read:?}");
    service.stop().await.unwrap();
    assert_eq!(before, projections(&c).await);
}

#[tokio::test]
async fn a_start_writes_the_hosts_again_in_the_version_of_the_setting() {
    let (bus, c) = context();
    let mut service = start_with(c.hub.clone(), Projector::default())
        .await
        .unwrap();
    let last = give(&bus, &mut service, example("evt.bridge.host.v1", "host"), 0).await;
    service.stop().await.unwrap();
    // This start saves the picture, and the next ones begin from it.
    let service = start_with(c.hub.clone(), Projector::default())
        .await
        .unwrap();
    service.stop().await.unwrap();
    let first = get(&c, "host.host-a").await;
    let v2 = example("doc.state.host.v2", "from-bridge-host");
    assert_ne!(first["trees"], v2["trees"]);
    for version in [HostVersion::V2, HostVersion::V2, HostVersion::V1] {
        let counted = rejection::RejectOnce::new(c.hub.clone());
        let service = start_with(counted.clone(), Projector::stating_hosts(version))
            .await
            .unwrap();
        assert!(!entries(&counted).contains(&last), "{version:?}");
        service.stop().await.unwrap();
        let doc = get(&c, "host.host-a").await;
        if version == HostVersion::V2 {
            assert_eq!(doc["trees"], v2["trees"]);
            assert_eq!(doc["folded"], first["folded"]);
        } else {
            assert_eq!(doc, first);
        }
    }
}

#[tokio::test]
async fn a_start_saves_the_prefix_before_finishing_the_pending_tail() {
    let (bus, c) = context();
    let mut service = start_with(c.hub.clone(), Projector::default())
        .await
        .unwrap();
    let event = || example("evt.forge.issue.v1", "opened-with-text");
    let prefix = give(&bus, &mut service, event(), 0).await;
    service.stop().await.unwrap();

    let mut pending = event();
    pending["env"]["id"] = json!("pending-tail");
    pending["body"]["number"] = json!(50);
    let place = bus.inject("evt.forge.issue", serde_json::to_vec(&pending).unwrap());
    let message = Message::decode(&serde_json::to_vec(&pending).unwrap(), place.clone()).unwrap();
    let key = format!("doc.state.event.{:020}", place.seq);
    c.hub
        .doc_create(&key, json!({"message": message.to_json(), "pending": true}))
        .await
        .unwrap();

    let counted = rejection::RejectOnce::new(c.hub.clone());
    counted.arm("listing timeout:doc.state.event.");
    let mut service = start_with(counted.clone(), Projector::default())
        .await
        .unwrap();
    let done = service
        .wait(|s| s.handled.iter().any(|(p, _, _)| p == &place))
        .await;
    let handled = done.handled.iter().find(|(p, _, _)| p == &place).unwrap();
    assert_eq!(handled.2, Handled::Done);
    assert!(counted.fired());
    assert_eq!(get(&c, HEAD).await["through"], prefix);
    let timeline = get(&c, "timeline.demo.50").await;
    assert_eq!(timeline["folded"]["place"], place.seq);
    let read = entries(&counted);
    assert_eq!(read.iter().filter(|&&seq| seq == prefix).count(), 1);
    let committed = c.hub.doc_get(&key).await.unwrap().unwrap();
    assert!(committed.value["pending"].is_null());
    service.stop().await.unwrap();
}

#[tokio::test]
async fn startup_repairs_partial_pending_tail_writes_before_delivery() {
    for warm in [false, true] {
        let (bus, c) = context();
        let projector = if warm {
            Projector::saving_every(1)
        } else {
            Projector::default()
        };
        let mut service = start_with(c.hub.clone(), projector).await.unwrap();
        let mut event = example("evt.forge.issue.v1", "opened-with-text");
        event["body"]["number"] = json!(50);
        let prefix = give(&bus, &mut service, event.clone(), 0).await;
        service.stop().await.unwrap();
        if warm {
            assert_eq!(get(&c, HEAD).await["through"], prefix);
        }

        event["env"]["id"] = json!("interrupted-tail");
        let bytes = serde_json::to_vec(&event).unwrap();
        let place = bus.inject("evt.forge.issue", bytes.clone());
        let message = Message::decode(&bytes, place.clone()).unwrap();
        let index = format!("doc.state.event.{:020}", place.seq);
        c.hub
            .doc_create(
                &index,
                json!({"message": message.to_json(), "pending": true}),
            )
            .await
            .unwrap();

        let key = "doc.state.timeline.demo.50";
        let original = c.hub.doc_get(key).await.unwrap().unwrap();
        let mut partial = original.value.clone();
        partial["folded"] = json!({"id": "interrupted-tail", "place": place.seq});
        c.hub
            .doc_update(key, partial.clone(), original.revision)
            .await
            .unwrap();
        partial["issue"] = json!(51);
        let stray = "doc.state.timeline.demo.51";
        c.hub.doc_create(stray, partial).await.unwrap();

        let delivery = bus.gate(&format!("create:{index}"));
        let mut service = start_with(c.hub.clone(), Projector::default())
            .await
            .unwrap();
        delivery.reached().await;
        assert_eq!(
            c.hub.doc_get(key).await.unwrap().unwrap().value,
            original.value
        );
        assert_eq!(
            c.hub.doc_get(stray).await.unwrap().unwrap().value["withdrawn"],
            true
        );
        assert_eq!(get(&c, HEAD).await["through"], prefix);
        delivery.open();

        let done = service
            .wait(|s| s.handled.iter().any(|(p, _, _)| p == &place))
            .await;
        let handled = done.handled.iter().find(|(p, _, _)| p == &place).unwrap();
        assert_eq!(handled.2, Handled::Done);
        let committed = c.hub.doc_get(&index).await.unwrap().unwrap();
        assert!(committed.value["pending"].is_null());
        service.stop().await.unwrap();
    }
}

#[tokio::test]
async fn startup_repairs_a_pending_withdrawal_with_the_prefix_stamp() {
    let mut landed = example("evt.lander.landed.v1", "by-rules");
    landed["env"]["about"]
        .as_object_mut()
        .unwrap()
        .remove("issue");
    let mut status = example("evt.lander.status.v1", "ready");
    status["body"]["repo"] = json!("demo");
    status["body"]["pr"] = json!(18);
    for event in [landed, status] {
        check_pending_withdrawal(event).await;
    }
}

async fn check_pending_withdrawal(mut unlinked: Value) {
    let issue = example("evt.forge.issue.v1", "opened-with-text");
    let mut link = example("evt.forge.pr.v1", "opened");
    for event in [&mut unlinked, &mut link] {
        event["env"]["about"]["repo"] = json!("demo");
        event["env"]["about"]["pr"] = json!(18);
    }
    link["env"]["about"]["issue"] = json!(17);
    link["env"]["about"]["head"] = unlinked["env"]["about"]["head"].clone();
    let mut assign = example("evt.coordinator.decision.v2", "assign");
    assign["env"]["about"] = json!({"repo":"demo","issue":17});

    for warm in [false, true] {
        let (bus, c) = context();
        let (_, full) = context();
        let projector = if warm {
            Projector::saving_every(3)
        } else {
            Projector::default()
        };
        let reference = Projector::default();
        let first = c.hub.clock().now();
        for (v, seconds) in [
            (issue.clone(), 0),
            (unlinked.clone(), -5),
            (assign.clone(), 10),
        ] {
            let bytes = serde_json::to_vec(&v).unwrap();
            let place = bus.inject(v["env"]["kind"].as_str().unwrap(), bytes.clone());
            bus.remove(&place);
            let m = Message::decode(
                &bytes,
                place.with_accepted_at(first + chrono::Duration::seconds(seconds)),
            )
            .unwrap();
            assert_eq!(projector.handle(&c, &m).await, Handled::Done);
            assert_eq!(reference.handle(&full, &m).await, Handled::Done);
        }
        let prefix = get(&c, "usual.demo").await;
        assert_eq!(prefix["folded"]["place"], 3);
        assert!(!prefix["rows"].as_array().unwrap().is_empty());
        if warm {
            assert_eq!(get(&c, HEAD).await["through"], 3);
        }
        let bytes = serde_json::to_vec(&link).unwrap();
        let place = bus.inject("evt.forge.pr", bytes.clone());
        assert_eq!(place.seq, 4);
        let m = Message::decode(&bytes, place.clone()).unwrap();
        // A fresh projector without a saved picture folds all four entries.
        assert_eq!(Projector::default().handle(&full, &m).await, Handled::Done);
        let expected = get(&full, "usual.demo").await;
        let index = format!("doc.state.event.{:020}", place.seq);
        bus.cut(&index, 1);
        assert!(matches!(projector.handle(&c, &m).await, Handled::Stuck(_)));
        if unlinked["env"]["kind"] == "evt.lander.landed" {
            // Only a named task finishes on landed. Simulate the interrupted
            // withdrawal here. A ready status below produces it directly.
            let key = "doc.state.usual.demo";
            let old = c.hub.doc_get(key).await.unwrap().unwrap();
            let mut partial = prefix.clone();
            partial["withdrawn"] = json!(true);
            partial["rows"] = json!([]);
            c.hub.doc_update(key, partial, old.revision).await.unwrap();
        } else {
            assert_eq!(expected["withdrawn"], true);
            assert_eq!(expected["folded"], prefix["folded"]);
            assert_eq!(get(&c, "usual.demo").await, expected);
        }
        assert_eq!(
            c.hub.doc_get(&index).await.unwrap().unwrap().value["pending"],
            true
        );
        let delivery = bus.gate(&format!("create:{index}"));
        let mut service = start_with(c.hub.clone(), Projector::default())
            .await
            .unwrap();
        delivery.reached().await;
        assert_eq!(get(&c, "usual.demo").await, prefix, "warm={warm}");
        assert_eq!(get(&c, HEAD).await["through"], 3);
        delivery.open();
        let done = service
            .wait(|s| s.handled.iter().any(|(p, _, _)| p == &place))
            .await;
        assert_eq!(
            done.handled.iter().find(|(p, _, _)| p == &place).unwrap().2,
            Handled::Done
        );
        service.stop().await.unwrap();
        assert_eq!(projections(&c).await, projections(&full).await);

        if expected["withdrawn"] == true {
            // Now the withdrawal belongs to the committed prefix.
            let mut issue = issue.clone();
            issue["env"]["id"] = json!("later-issue");
            let bytes = serde_json::to_vec(&issue).unwrap();
            let next = bus.inject("evt.forge.issue", bytes.clone());
            let index = format!("doc.state.event.{:020}", next.seq);
            let msg = Message::decode(&bytes, next).unwrap();
            c.hub
                .doc_create(&index, json!({"message":msg.to_json(),"pending":true}))
                .await
                .unwrap();
            let delivery = bus.gate(&format!("create:{index}"));
            let service = start_with(c.hub.clone(), Projector::default())
                .await
                .unwrap();
            delivery.reached().await;
            assert_eq!(get(&c, "usual.demo").await, expected);
            delivery.open();
            service.stop().await.unwrap();
        }
    }
}

/// `v` as the hub took it `seconds` after `first`. The service gets it from the
/// caller alone.
fn taken(bus: &MemoryHub, mut v: Value, first: hgl_ai_kit::Time, seconds: i64) -> Message {
    let kind = v["env"]["kind"].as_str().unwrap().to_owned();
    v["env"]["id"] = json!(format!("taken-{seconds}"));
    let bytes = serde_json::to_vec(&v).unwrap();
    let place = bus.inject(&kind, bytes.clone());
    bus.remove(&place);
    let at = first + chrono::Duration::seconds(seconds);
    Message::decode(&bytes, place.with_accepted_at(at)).unwrap()
}

/// Waits for room and for the owner in turn. The one that event `n` ends took
/// 10 * `n` seconds.
fn wait_in_turn(bus: &MemoryHub, first: hgl_ai_kit::Time, n: i64) -> Message {
    let cause = if n % 2 == 0 { "room" } else { "owner" };
    taken(bus, park_for(cause), first, 5 * n * (n + 1))
}

fn shown(n: i64) -> Projector {
    Projector::showing(Shown::new(n).unwrap())
}

#[tokio::test]
async fn a_start_shows_another_number_of_durations_without_a_full_read() {
    let (bus, c) = context();
    let saving = Projector::saving_every(1);
    let first = c.hub.clock().now();
    let events: Vec<_> = (0..9).map(|n| wait_in_turn(&bus, first, n)).collect();
    for m in &events {
        assert_eq!(saving.handle(&c, m).await, Handled::Done);
    }
    let last = events.last().unwrap().place.seq;
    assert_eq!(get(&c, HEAD).await["through"], last);

    let counted = rejection::RejectOnce::new(c.hub.clone());
    for (n, recent, usual) in [
        (2, json!([50, 70]), 60),
        (50, json!([10, 30, 50, 70]), 40),
        (3, json!([30, 50, 70]), 50),
    ] {
        entries(&counted);
        let service = start_with(counted.clone(), shown(n)).await.unwrap();
        let doc = get(&c, "usual.demo").await;
        let read = entries(&counted);
        service.stop().await.unwrap();
        assert!(read.iter().all(|&seq| seq > last), "{n}: {read:?}");
        let room = usual_row(&doc, "room", None).unwrap();
        assert_eq!(room["recent_s"], recent, "{n}");
        assert_eq!(room["usual_s"], usual, "{n}");
        assert_eq!(room["count"], recent.as_array().unwrap().len());

        let (_, whole) = context();
        let p = shown(n);
        for m in &events {
            assert_eq!(p.handle(&whole, m).await, Handled::Done);
        }
        assert_eq!(doc, get(&whole, "usual.demo").await, "{n}");
    }
}

// The copy from before the link has documents of the number before.
#[tokio::test]
async fn a_late_link_after_a_start_with_another_number_shows_that_number() {
    let (bus, c) = context();
    let saving = Projector::saving_every(1);
    let first = c.hub.clock().now();
    let mut review = example("evt.forge.review.v1", "changes-with-text");
    let mut link = example("evt.forge.pr.v1", "opened");
    for event in [&mut review, &mut link] {
        event["env"]["about"] = json!({"repo":"demo","pr":18,"head":"a".repeat(40)});
    }
    link["env"]["about"]["issue"] = json!(17);
    let mut events: Vec<_> = (0..6).map(|n| wait_in_turn(&bus, first, n)).collect();
    events.push(taken(&bus, review, first, 151));
    let point = events.last().unwrap().place.seq;
    events.extend((6..9).map(|n| wait_in_turn(&bus, first, n)));
    for m in &events {
        assert_eq!(saving.handle(&c, m).await, Handled::Done);
    }

    let counted = rejection::RejectOnce::new(c.hub.clone());
    let p = shown(1);
    let service = start_with(counted.clone(), p.clone()).await.unwrap();
    service.stop().await.unwrap();
    events.push(taken(&bus, link, first, 400));
    let c = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    let handled = p.handle(&c, events.last().unwrap()).await;
    assert_eq!(handled, Handled::Done);
    let read = entries(&counted);
    assert!(read.iter().all(|&seq| seq >= point), "{read:?}");

    let (_, whole) = context();
    let all = shown(1);
    for m in &events {
        assert_eq!(all.handle(&whole, m).await, Handled::Done);
    }
    let doc = get(&c, "usual.demo").await;
    assert_eq!(doc, get(&whole, "usual.demo").await);
    let room = usual_row(&doc, "room", None).unwrap();
    assert_eq!(room["recent_s"], json!([70]));
}

/// The good examples of the contracts whose directory `of` takes, as events in order.
pub(super) fn example_events(
    of: impl Fn(&str) -> bool,
) -> impl Iterator<Item = (&'static str, Message)> {
    let files: Vec<_> = inputs::CONTRACTS
        .keys()
        .map(String::as_str)
        .filter(|file| file.contains(".examples/ok/"))
        .filter(|file| of(file.rsplit('/').nth(2).unwrap_or_default()))
        .collect();
    assert!(files.len() > 40, "{}", files.len());
    files.into_iter().enumerate().filter_map(|(i, file)| {
        let mut wire: Value = serde_json::from_str(&inputs::CONTRACTS[file]).unwrap();
        wire["env"]["id"] = json!(format!("event-{i}"));
        let place = Place::new("EVT", i as u64 + 1);
        // An example can be of an envelope that the kit refuses before state.
        let m = Message::decode(&serde_json::to_vec(&wire).unwrap(), place).ok()?;
        Some((file, m))
    })
}

#[tokio::test]
async fn each_event_from_a_saved_picture_folds_as_in_one_run() {
    let (_, warm) = context();
    let (_, cold) = context();
    let one = Projector::default();
    let of_any_unit = |name: &str| {
        name.starts_with("evt.")
            || ["up.v1.examples", "override-record.v1.examples"].contains(&name)
    };
    for (file, m) in example_events(of_any_unit) {
        let expected = one.handle(&warm, &m).await;
        // Each a restart: it has what was saved after the event before.
        let restarted = Projector::saving_every(1);
        assert_eq!(expected, restarted.handle(&cold, &m).await, "{file}");
        let (a, b) = (picture(&warm).await, picture(&cold).await);
        let keys: BTreeSet<_> = a.keys().chain(b.keys()).collect();
        let differ: Vec<_> = keys.iter().filter(|k| a.get(**k) != b.get(**k)).collect();
        assert!(differ.is_empty(), "{file}: {differ:?}");
    }
    assert!(get(&cold, HEAD).await["entries"].is_u64());
}

#[tokio::test]
async fn a_late_event_and_an_unfinished_one_are_never_missed() {
    let (bus, c) = context();
    let after = || Projector::saving_every(1);
    let assign = example("evt.coordinator.decision.v2", "assign");
    let mut label = example("evt.forge.issue.v1", "labelled");
    label["body"]["number"] = json!(2399);
    apply(&after(), &c, label, 2).await;
    assert_eq!(get(&c, HEAD).await["through"], 2);

    // Its documents are not all written, so no picture may cover it.
    let key = "doc.state.task.hgl-ai.2399";
    bus.cut(key, 0);
    let stuck = msg(assign.clone(), 3);
    assert!(matches!(
        after().handle(&c, &stuck).await,
        Handled::Stuck(_)
    ));
    apply(&after(), &c, example("evt.forge.pr.v1", "read"), 4).await;
    assert_eq!(get(&c, HEAD).await["through"], 2);
    apply(&after(), &c, assign, 3).await;
    assert_eq!(get(&c, "task.hgl-ai.2399").await["slot"]["seq"], 88010);
    let head = get(&c, HEAD).await;
    assert_eq!((&head["through"], &head["entries"]), (&json!(4), &json!(3)));

    // Earlier than all that is saved: the picture is folded again with it.
    let early = example("override-record.v1", "merge-done");
    apply(&after(), &c, early, 1).await;
    assert_eq!(get(&c, HEAD).await["entries"], 4);
    let all = picture(&c).await;
    assert!(all.contains_key("doc.state.unit.lander"));
    bus.drop_docs();
    let p = Projector::default();
    let mut label = example("evt.forge.issue.v1", "labelled");
    label["body"]["number"] = json!(2399);
    for (seq, v) in [
        (1, example("override-record.v1", "merge-done")),
        (2, label),
        (3, example("evt.coordinator.decision.v2", "assign")),
        (4, example("evt.forge.pr.v1", "read")),
    ] {
        apply(&p, &c, v, seq).await;
    }
    assert_eq!(all, picture(&c).await);
}

pub(super) async fn health(hub: &dyn Hub) -> Value {
    let until = hub.clock().now() + chrono::Duration::minutes(1);
    let ask = Draft::new("req.state.health", json!({}));
    let Answer::Reply(reply) = hub.request(ask, until).await.unwrap() else {
        panic!("no health report")
    };
    let checks = reply.body["value"]["checks"].as_array().unwrap();
    let check = checks.iter().find(|c| c["name"] == "picture");
    check.expect("the check of the picture").clone()
}

#[tokio::test]
async fn health_tells_how_far_the_reading_is() {
    let (bus, c) = context();
    let p = Projector::default();
    for (n, v) in some_events().into_iter().enumerate() {
        apply(&p, &c, v, n as u64 + 1).await;
    }
    bus.only("req.*.health", &["operator"]);
    let operator = bus.connect("operator");
    let ups = || bus.stored().iter().filter(|s| s.subject == UP).count();
    let reading = bus.gate("get:doc.state.event.00000000000000000003");
    let (service, ()) = tokio::join!(hgl_ai_state::start(c.hub.clone()), async {
        reading.reached().await;
        let check = health(&operator).await;
        assert_eq!(check["level"], "fail");
        assert_eq!(ups(), 0, "deploy would take it as ready");
        let detail = check["detail"].as_str().unwrap();
        assert!(detail.contains("2 of 8 events read"), "{detail}");
        reading.open();
    });
    assert_eq!(ups(), 1);
    assert_eq!(health(&operator).await["level"], "ok");
    service.unwrap().stop().await.unwrap();

    // A start that cannot restore its picture never says that it is up.
    bus.cut("doc.state.event.writer", 0);
    assert!(hgl_ai_state::start(c.hub.clone()).await.is_err());
    assert_eq!(ups(), 1);
}

#[tokio::test]
async fn a_start_opens_its_consumer_before_up_and_reads_it_after() {
    let (bus, c) = context();
    let event = example("override-record.v1", "merge-done");
    let kind = event["env"]["kind"].as_str().unwrap().to_owned();
    let place = bus.inject(&kind, serde_json::to_vec(&event).unwrap());
    let ups = || bus.stored().iter().filter(|s| s.subject == UP).count();

    let hub = rejection::RejectOnce::new(c.hub.clone());
    hub.arm("consume:state");
    assert!(hgl_ai_state::start(hub.clone()).await.is_err());
    assert!(hub.fired());
    assert_eq!(ups(), 0, "deploy would take it as ready");

    hub.take_reads();
    let mut service = hgl_ai_state::start(hub.clone()).await.unwrap();
    service
        .wait(|s| s.handled.iter().any(|(p, _, _)| p == &place))
        .await;
    assert_eq!(ups(), 1);
    let calls = hub.take_reads();
    let first = |call: &str| calls.iter().position(|c| c == call).expect(call);
    let restored = first(&format!("doc.state.{HEAD}"));
    let up = first(&format!("publish:{UP}"));
    assert!(first("consume:state") < restored, "{calls:?}");
    assert!(restored < up && up < first("given"), "{calls:?}");
    service.stop().await.unwrap();
}

pub(super) async fn overwrite(c: &Ctx, key: &str, value: Value) {
    let key = format!("doc.state.{key}");
    let old = c.hub.doc_get(&key).await.unwrap().unwrap();
    c.hub.doc_update(&key, value, old.revision).await.unwrap();
}

/// As if a build with `fold` was the last writer, or one that names none.
async fn written_by(c: &Ctx, fold: Option<&str>) {
    let mut writer = json!({});
    if let Some(fold) = fold {
        writer = get(c, "event.writer").await;
        writer["fold"] = json!(fold);
    }
    overwrite(c, "event.writer", writer).await;
}

#[tokio::test]
async fn a_row_of_another_build_in_between_makes_the_next_start_read_everything() {
    // A build from before the saved picture claims with an empty value.
    for writer in [None, Some("another")] {
        let (_, c) = context();
        let p = Projector::saving_every(1);
        for seq in 1..=4 {
            apply(&p, &c, issue(100 + seq), seq).await;
        }
        let good = picture(&c).await;
        let task = "doc.state.task.demo.101";
        let mut row = good[task].clone();
        row["priority"] = json!("of another fold");
        written_by(&c, writer).await;
        overwrite(&c, "task.demo.101", row).await;

        // The first try claims the writer and is then cut short. Without an epoch
        // no picture holds, so there is nothing to compare.
        let counted = rejection::RejectOnce::new(c.hub.clone());
        let c = Ctx {
            unit: "state".into(),
            hub: counted.clone(),
        };
        let next = issue(105);
        if writer.is_some() {
            counted.arm("doc.state.task.");
            let cut = Projector::default().handle(&c, &msg(next.clone(), 5)).await;
            assert!(counted.fired() && matches!(cut, Handled::Stuck(_)));
        }
        entries(&counted);
        apply(&Projector::default(), &c, next, 5).await;
        let read = entries(&counted);
        assert!((1..=5).all(|seq| read.contains(&seq)), "{read:?}");
        assert_eq!(picture(&c).await[task], good[task]);
    }
}

#[tokio::test]
async fn a_document_whose_write_lost_its_answer_is_read_and_not_written_again() {
    const TASK: &str = "doc.state.task.demo.101";
    let (_, c) = context();
    let counted = rejection::RejectOnce::new(c.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    let p = Projector::default();
    apply(&p, &held, issue(101), 1).await;
    let before = c.hub.doc_get(TASK).await.unwrap().unwrap();
    counted.lose_answer(TASK);
    let mut next = issue(101);
    next["body"]["title"] = json!("another title");
    let cut = p.handle(&held, &msg(next.clone(), 2)).await;
    assert!(!matches!(cut, Handled::Done), "{cut:?}");
    let written = c.hub.doc_get(TASK).await.unwrap().unwrap();
    assert!(written.revision > before.revision);

    // The same program tries again, or a new one that has no picture.
    for p in [p, Projector::default()] {
        apply(&p, &held, next.clone(), 2).await;
        let now = c.hub.doc_get(TASK).await.unwrap().unwrap();
        assert_eq!(
            (now.revision, &now.value),
            (written.revision, &written.value)
        );
    }
}

#[tokio::test]
async fn a_usual_row_of_another_build_is_mended_without_a_full_read() {
    let (bus, c) = context();
    let p = Projector::saving_every(1);
    let first = c.hub.clock().now();
    for n in 0..5 {
        let m = wait_in_turn(&bus, first, n);
        assert_eq!(p.handle(&c, &m).await, Handled::Done);
    }
    let good = get(&c, "usual.demo").await;
    let mut other = good.clone();
    other["rows"] = json!([]);
    overwrite(&c, "usual.demo", other).await;
    written_by(&c, Some("another")).await;
    let counted = rejection::RejectOnce::new(c.hub.clone());
    let c = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    apply(&Projector::default(), &c, issue(12), 6).await;
    let read = entries(&counted);
    assert!(read.iter().all(|&seq| seq > 5), "{read:?}");
    assert_eq!(get(&c, "usual.demo").await, good);
}

pub(super) fn issue(number: u64) -> Value {
    let mut issue = example("evt.forge.issue.v1", "opened-with-text");
    issue["body"]["number"] = json!(number);
    issue
}

const PARTS: &str = "doc.state.picture.";
pub(super) const FOLDS: &str = "picture.folds";

/// The folds that have a saved picture. Each has all its parts, and no key is there that
/// the next writer would not find without a list.
pub(super) async fn saved_folds(c: &Ctx) -> Vec<String> {
    let (mut folds, mut there) = (Vec::new(), BTreeSet::new());
    for key in c.hub.doc_keys(PARTS).await.unwrap() {
        let name = key.strip_prefix(PARTS).unwrap();
        match name.strip_prefix("head.") {
            Some(fold) => folds.push(fold.to_owned()),
            None if name != "folds" => drop(there.insert(name.to_owned())),
            None => {}
        }
    }
    let known = get(c, FOLDS).await;
    let slots = known["slots"].as_object().unwrap();
    let live = slots.keys().filter(|fold| known["gone"][*fold].is_null());
    assert!(live.eq(&folds), "{known}: {folds:?}");
    for name in there {
        let slot = name.rsplit_once('.').is_some_and(|(fold, n)| {
            let n: u64 = n.parse().unwrap();
            slots
                .get(fold)
                .is_some_and(|slots| n < slots.as_u64().unwrap())
        });
        // An old part is found by the list, or was.
        let old = !known["list_from"].is_null() || !known["left"].is_null();
        assert!(
            slot || old || name.starts_with("left."),
            "{name} is not known"
        );
    }
    for fold in &folds {
        assert_whole(c, fold).await;
    }
    folds
}

/// Each part that the picture of `fold` names is there, with the text that it had.
pub(super) async fn assert_whole(c: &Ctx, fold: &str) {
    let head = get(c, &format!("picture.head.{fold}")).await;
    for section in head["sections"].as_array().unwrap() {
        for part in section["parts"].as_array().unwrap() {
            let name = part.as_str().unwrap();
            let text = text_of(&get(c, &format!("picture.{name}")).await);
            let digest = head["digests"][name].as_str().unwrap_or(name);
            assert_eq!(sha256(&text), digest, "{fold}: {name}");
        }
    }
}

/// Of a stored part. One of an earlier build is not compressed.
pub(super) fn text_of(part: &Value) -> String {
    if let Some(text) = part["text"].as_str() {
        return text.to_owned();
    }
    use base64::{Engine, engine::general_purpose::STANDARD};
    let data = STANDARD.decode(part["zstd"].as_str().unwrap()).unwrap();
    String::from_utf8(zstd::stream::decode_all(data.as_slice()).unwrap()).unwrap()
}

fn sha256(text: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(text))
}

/// The keys of saved pictures that the hub ever had. One that was removed is still a key,
/// until its marker goes.
fn keys_ever(bus: &MemoryHub) -> usize {
    let writes = bus.writes().into_iter().map(|write| write.name);
    let names: BTreeSet<_> = writes.filter(|name| name.starts_with(PARTS)).collect();
    names.len()
}

/// As [`context`], with its clock.
pub(super) fn timed() -> (MemoryHub, Ctx, hgl_ai_kit::clock::ScriptedClock) {
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    (bus, c, clock)
}

/// After this what a program that was replaced can have written is looked for.
pub(super) fn an_hour() -> chrono::Duration {
    chrono::Duration::hours(1)
}

/// After this no earlier build can still write.
fn a_day() -> chrono::Duration {
    chrono::Duration::days(1)
}

/// The number of slots of `fold`. After its first save that is the next one to be used.
async fn slots(c: &Ctx, fold: &str) -> u64 {
    get(c, FOLDS).await["slots"][fold].as_u64().unwrap()
}

/// The lists that the hub was asked for since the last call.
pub(super) fn lists(hub: &rejection::RejectOnce) -> Vec<String> {
    let mut calls = hub.take_reads();
    calls.retain(|call| call.starts_with("list:"));
    calls
}

#[tokio::test]
async fn no_start_and_no_save_lists_the_parts() {
    let (bus, c) = context();
    let counted = rejection::RejectOnce::new(c.hub.clone());
    for start in 0..2 {
        let saving = Projector::saving_every(1);
        let mut service = start_with(counted.clone(), saving).await.unwrap();
        for n in [2 * start, 2 * start + 1] {
            let last = give(&bus, &mut service, issue(101 + n as u64), n).await;
            assert_eq!(get(&c, HEAD).await["through"], last);
        }
        service.stop().await.unwrap();
        assert_eq!(of_pictures(&counted), 0);
        assert_eq!(saved_folds(&c).await.len(), 1);
    }
}

#[tokio::test]
async fn a_save_that_fails_between_two_parts_leaves_the_right_ones_after_the_next() {
    // With `written` the part is there, and only the answer was lost.
    for (written, n) in [(false, 1), (true, 1), (true, 0)] {
        let (_, c) = context();
        let counted = rejection::RejectOnce::new(c.hub.clone());
        let held = Ctx {
            unit: "state".into(),
            hub: counted.clone(),
        };
        let a = Projector::saving_as("a", 1);
        apply(&a, &held, issue(101), 1).await;
        lists(&counted);
        counted.fail_part(n, written);
        apply(&a, &held, issue(102), 2).await;
        assert!(counted.part_failed());
        let told = a.checks(&held).await;
        assert!(told.iter().any(|c| c.name == "saved picture"));
        assert_eq!(get(&c, "picture.head.a").await["through"], 1);

        apply(&a, &held, issue(103), 3).await;
        let calls = counted.take_reads();
        let of = |kind: &str| calls.iter().filter(|c| c.starts_with(kind)).count();
        assert_eq!(of("list:"), 0, "{written}");
        assert_eq!(of("at:"), 0, "{written}");
        assert_eq!(get(&c, "picture.head.a").await["through"], 3);
        assert_eq!(saved_folds(&c).await, ["a"], "{written}");
        // A start can use it.
        apply(&Projector::saving_as("a", 1), &held, issue(104), 4).await;
        let read: BTreeSet<_> = entries(&counted).into_iter().collect();
        assert_eq!(read, [4].into(), "{written}");
    }
}

#[tokio::test]
async fn a_skip_a_retry_and_a_rebuild_end_the_pictures_of_both_folds() {
    let mut skip = example("override-record.v1", "skip-done");
    skip["env"]["kind"] = json!("evt.state.override");
    skip["body"]["item"]["id"] = json!("event-1");
    for case in ["skip", "retry", "unskip", "rebuild"] {
        let (_, c) = context();
        let (_, whole) = context();
        let counted = rejection::RejectOnce::new(c.hub.clone());
        let c = Ctx {
            unit: "state".into(),
            hub: counted.clone(),
        };
        let of = |fold: &str| Projector::saving_as(fold, 1);
        let both = async |fold: &str, event: Value, seq: u64| {
            apply(&of(fold), &c, event.clone(), seq).await;
            apply(&Projector::default(), &whole, event, seq).await;
        };
        both("a", issue(101), 1).await;
        if matches!(case, "retry" | "unskip") {
            both("a", skip.clone(), 2).await;
        } else {
            both("a", issue(102), 2).await;
        }
        both("a", issue(103), 3).await;
        both("b", issue(104), 4).await;
        assert_eq!(saved_folds(&c).await, ["a", "b"], "{case}");

        // Each by `b`. None of them may leave the picture of `a` in use.
        let last = match case {
            "skip" => {
                both("b", skip.clone(), 5).await;
                5
            }
            // Given again by an unskip, whose record has not come.
            "retry" => {
                both("b", issue(101), 1).await;
                4
            }
            // The record of an unskip that was done.
            "unskip" => {
                let mut unskip = skip.clone();
                unskip["body"]["way"] = json!("unskip");
                unskip["body"]["request"] = json!("give-again");
                both("b", unskip, 5).await;
                5
            }
            _ => {
                let done = rebuild(&of("b"), &c, 5).await;
                assert!(matches!(done, hgl_ai_kit::WayOutcome::Done(_)), "{done:?}");
                4
            }
        };
        assert!(!usable(&c, "a").await, "{case}");
        entries(&counted);
        both("a", issue(105), last + 1).await;
        let read: BTreeSet<_> = entries(&counted).into_iter().collect();
        assert_eq!(read, (1..=last + 1).collect(), "{case}");
        // Not the other way round: `c` has the rebuild's own records too.
        for (key, doc) in picture(&whole).await {
            let found = c.hub.doc_get(&key).await.unwrap();
            assert_eq!(found.unwrap().value, doc, "{case}: {key}");
        }
    }
}

async fn rebuild(p: &Projector, c: &Ctx, seq: u64) -> hgl_ai_kit::WayOutcome {
    rebuild_key(p, c, "doc.state.task.demo.101", seq).await
}

async fn rebuild_key(p: &Projector, c: &Ctx, key: &str, seq: u64) -> hgl_ai_kit::WayOutcome {
    let mut request = example("override.state.v2", "rebuild-thread");
    request["body"]["item"]["id"] = json!(key);
    let request = msg(request, seq);
    let ov = serde_json::from_value(request.body.clone()).unwrap();
    p.way(c, &request, &ov).await
}

/// Whether a start of `fold` can use a saved picture.
pub(super) async fn usable(c: &Ctx, fold: &str) -> bool {
    let key = format!("doc.state.picture.head.{fold}");
    let head = c.hub.doc_get(&key).await.unwrap();
    let epoch = get(c, "event.writer").await["epoch"].clone();
    head.is_some_and(|head| head.value["through"].is_u64() && head.value["epoch"] == epoch)
}

#[tokio::test]
async fn a_rebuild_ends_every_picture_from_before_it_is_done() {
    for key in ["task.demo.101", "thread.demo.101"] {
        // `epoch` is false where a build that knows none began the rebuild.
        for epoch in [true, false] {
            let (bus, c) = context();
            let counted = rejection::RejectOnce::new(c.hub.clone());
            let held = Ctx {
                unit: "state".into(),
                hub: counted.clone(),
            };
            let of = |fold: &str| Projector::saving_as(fold, 1);
            apply(&of("a"), &c, issue(101), 1).await;
            apply(&of("b"), &c, issue(102), 2).await;
            let good = get(&c, key).await;
            overwrite(&c, key, json!({"damaged":true})).await;
            // No write of a saved picture works, and none is needed.
            counted.refuse(Some("doc.state.picture.head.a"));
            let name = format!("doc.state.{key}");
            let write = bus.gate(&format!("put:{name}"));
            let first = of("a");
            tokio::select! {
                _ = rebuild_key(&first, &held, &name, 9) => panic!("{key} was not written"),
                () = write.reached() => {}
            }
            assert!(!usable(&c, "a").await && !usable(&c, "b").await, "{key}");
            if !epoch {
                let mut writer = get(&c, "event.writer").await;
                writer.as_object_mut().unwrap().remove("epoch");
                overwrite(&c, "event.writer", writer).await;
            }
            // Another fold takes over in between, and saves its own.
            apply(&of("b"), &c, issue(103), 3).await;
            assert!(usable(&c, "b").await, "{key}");
            let done = rebuild_key(&of("a"), &held, &name, 9).await;
            assert!(matches!(done, hgl_ai_kit::WayOutcome::Done(_)), "{done:?}");
            assert_eq!(get(&c, key).await, good, "{key}");
            // The one of a task was finished as the other fold took over, before
            // that read everything. Its picture is from after the rebuild.
            assert_eq!(usable(&c, "b").await, key == "task.demo.101", "{key}");
            assert!(!usable(&c, "a").await, "{key}");
        }
    }
}

// Another writer has a picture from before the commit, and no epoch can begin after
// that. The delivery is not done until one does.
#[tokio::test]
async fn a_picture_from_before_the_commit_is_ended_on_redelivery() {
    let mut skip = example("override-record.v1", "skip-done");
    skip["env"]["kind"] = json!("evt.state.override");
    skip["body"]["item"]["id"] = json!("event-1");
    let mut unskip = skip.clone();
    unskip["body"]["way"] = json!("unskip");
    unskip["body"]["request"] = json!("give-again");
    for (case, second, event, seq) in [
        ("skip", issue(102), skip.clone(), 4),
        ("unskip", skip.clone(), unskip, 4),
        ("retry", skip, issue(101), 1),
    ] {
        let (bus, c) = context();
        let counted = rejection::RejectOnce::new(c.hub.clone());
        let held = Ctx {
            unit: "state".into(),
            hub: counted.clone(),
        };
        let a = Projector::saving_as("a", 1);
        apply(&a, &c, issue(101), 1).await;
        apply(&a, &c, second, 2).await;
        apply(&Projector::saving_as("b", 1), &c, issue(103), 3).await;
        let mut before = get(&c, "picture.head.b").await;
        assert!(before["through"].is_u64());

        let commit = bus.gate(&format!("put:doc.state.event.{seq:020}"));
        let message = msg(event.clone(), seq);
        let (cut, ()) = tokio::join!(a.handle(&held, &message), async {
            commit.reached().await;
            assert!(!usable(&c, "b").await, "{case}");
            apply(&Projector::saving_as("b", 1), &c, issue(105), 5).await;
            // It saves none itself where it sees the entry that is not committed.
            if !usable(&c, "b").await {
                before["epoch"] = get(&c, "event.writer").await["epoch"].clone();
                overwrite(&c, "picture.head.b", before).await;
            }
            counted.refuse(Some("doc.state.event.writer"));
            commit.open();
        });
        assert!(matches!(cut, Handled::Stuck(_)), "{case}: {cut:?}");
        let entry = get(&c, &format!("event.{seq:020}")).await;
        assert!(entry["pending"].is_null(), "{case}: it is committed");
        assert!(usable(&c, "b").await, "{case}");
        let again = a.handle(&held, &message).await;
        assert!(matches!(again, Handled::Stuck(_)), "{case}: {again:?}");
        counted.refuse(None);
        apply(&a, &held, event, seq).await;
        assert!(!usable(&c, "b").await, "{case}");
    }
}

#[tokio::test]
async fn a_picture_saved_as_a_rebuild_begins_is_ended() {
    let (bus, c) = context();
    let a = Projector::saving_as("a", 1);
    apply(&a, &c, issue(101), 1).await;
    let claim = bus.gate("put:doc.state.event.writer");
    let b = Projector::saving_as("b", 1);
    let (done, ()) = tokio::join!(rebuild(&b, &c, 3), async {
        claim.reached().await;
        apply(&a, &c, issue(102), 2).await;
        assert!(usable(&c, "a").await);
        claim.open();
    });
    assert!(matches!(done, hgl_ai_kit::WayOutcome::Done(_)), "{done:?}");
    assert!(!usable(&c, "a").await);
}

/// An edit of one issue. Each one differs from the one before.
fn edit(n: u64) -> Value {
    let mut edit = issue(101);
    edit["body"]["body"] = json!(format!("Text {n}."));
    edit
}

#[tokio::test]
async fn a_thousand_saves_leave_no_more_keys_than_two() {
    let (bus, c) = context();
    let p = Projector::saving_as("a", 1);
    let mut after_two = 0;
    for seq in 1..=1_000 {
        apply(&p, &c, edit(seq), seq).await;
        if seq == 2 {
            after_two = keys_ever(&bus);
        }
    }
    assert_eq!(get(&c, "picture.head.a").await["through"], 1_000);
    assert_eq!(saved_folds(&c).await, ["a"]);
    let keys = keys_ever(&bus);
    println!("one fold: {after_two} keys after 2 saves, {keys} after 1,000");
    assert!(keys <= after_two, "{keys} and {after_two}");
}

/// The revisions of saved texts that the hub still has, and their bytes.
async fn kept(bus: &MemoryHub, c: &Ctx) -> (usize, usize) {
    let mut by_key: BTreeMap<String, Vec<hgl_ai_kit::Revision>> = BTreeMap::new();
    for write in bus.writes() {
        let part = write.name.strip_prefix(PARTS);
        if part.is_some_and(|name| !name.starts_with("head.") && name != "folds") {
            by_key.entry(write.name).or_default().push(write.revision);
        }
    }
    let (mut revisions, mut bytes) = (0, 0);
    for (key, written) in by_key {
        // The hub keeps no more of a key.
        for &at in written
            .iter()
            .rev()
            .take(hgl_ai_kit::hub::nats::HISTORY as usize)
        {
            if let Some(doc) = c.hub.doc_get_at(&key, at).await.unwrap() {
                // An empty slot has a document with no text.
                let Some(text) = doc.value["zstd"].as_str() else {
                    assert_eq!(doc.value, json!({}));
                    continue;
                };
                revisions += 1;
                bytes += text.len();
            }
        }
    }
    (revisions, bytes)
}

/// The slots that the head of `fold` names, and the bytes that it says are in them.
async fn named(c: &Ctx, fold: &str) -> (usize, usize) {
    let sizes = get(c, &format!("picture.head.{fold}")).await["sizes"].clone();
    let sizes = sizes.as_object().unwrap();
    let bytes = sizes.values().map(|n| n.as_u64().unwrap() as usize);
    (sizes.len(), bytes.sum())
}

#[tokio::test]
async fn many_saves_leave_each_kept_fold_one_picture_and_no_old_revision() {
    let (bus, c) = context();
    let both = ["a", "b"].map(|fold| Projector::saving_as(fold, 1));
    for seq in 1..=200 {
        let mut event = edit(seq);
        event["body"]["number"] = json!(101 + seq % 7 * 40);
        apply(&both[seq as usize / 50 % 2], &c, event, seq).await;
        if seq % 20 == 0 {
            let mut all = (0, 0);
            for fold in saved_folds(&c).await {
                let (slots, bytes) = named(&c, &fold).await;
                all = (all.0 + slots, all.1 + bytes);
            }
            assert_eq!(kept(&bus, &c).await, all, "{seq}");
        }
    }
    assert_eq!(saved_folds(&c).await, ["a", "b"]);
}

// The next save writes fewer parts than the one that was cut short.
#[tokio::test]
async fn a_smaller_save_leaves_nothing_of_a_larger_one_that_was_cut_short() {
    let (bus, c) = context();
    let counted = rejection::RejectOnce::new(c.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    apply(&Projector::saving_as("a", 1), &c, edit(1), 1).await;
    let first = slots(&c, "a").await;
    // Each issue has parts of its own.
    let large = Projector::saving_as("a", 12);
    for seq in 2..=12 {
        apply(&large, &held, issue(seq * 50), seq).await;
    }
    let write = counted.hold_text(&format!("{PARTS}a.{}", first + 15));
    let mut save = Box::pin(apply(&large, &held, issue(650), 13));
    tokio::select! {
        () = &mut save => panic!("it wrote too few parts"),
        () = write.reached.notified() => {}
    }
    drop(save);
    drop(large);
    assert!(kept(&bus, &c).await.0 > named(&c, "a").await.0 + 10);
    assert_whole(&c, "a").await;

    // The tail is gone before a new part is written. The last slot is emptied last.
    let next = Projector::saving_as("a", 1);
    let last = slots(&c, "a").await - 1;
    let emptied = counted.hold_write(&format!("{PARTS}a.{last}"));
    let mut save = Box::pin(apply(&next, &held, edit(14), 14));
    tokio::select! {
        () = &mut save => panic!("it wrote no part"),
        () = emptied.reached.notified() => {}
    }
    let write = counted.hold_text(&format!("{PARTS}a.{first}"));
    emptied.open.notify_one();
    tokio::select! {
        () = &mut save => panic!("it wrote no part"),
        () = write.reached.notified() => {}
    }
    assert_eq!(kept(&bus, &c).await, named(&c, "a").await);
    write.open.notify_one();
    save.await;
    assert_eq!(kept(&bus, &c).await, named(&c, "a").await);
}

/// The slots of fold `a` that its head does not name, also ones that are not there yet.
async fn free_slots(c: &Ctx) -> Vec<u64> {
    let digests = get(c, "picture.head.a").await["digests"].clone();
    let most = slots(c, "a").await + 100;
    (0..most)
        .filter(|n| digests.get(format!("a.{n}")).is_none())
        .collect()
}

// The one before goes on once the next one has emptied the slots, and while that one writes.
#[tokio::test]
async fn a_save_that_was_overtaken_adds_nothing_to_the_next() {
    // Its free slots are new, or were used before and are empty.
    for used in [false, true] {
        let (bus, c) = context();
        let hubs = [(); 2].map(|()| rejection::RejectOnce::new(c.hub.clone()));
        let [old, new] = [0, 1].map(|n| Ctx {
            unit: "state".into(),
            hub: hubs[n].clone(),
        });
        // Each issue has parts of its own.
        let of = |seq: u64| {
            let mut event = edit(seq);
            event["body"]["number"] = json!((seq % 11 + 2) * 50);
            event
        };
        let many = Projector::saving_as("a", 11);
        let mut seq = 0;
        for _ in 0..if used { 22 } else { 0 } {
            seq += 1;
            apply(&many, &c, of(seq), seq).await;
        }
        drop(many);
        seq += 1;
        apply(&Projector::saving_as("a", 1), &c, edit(seq), seq).await;
        let (_, before) = named(&c, "a").await;
        let free = free_slots(&c).await;
        let slot = |n: u64| format!("{PARTS}a.{n}");
        let there = c.hub.doc_get(&slot(free[12])).await.unwrap();
        assert_eq!(there.map(|doc| doc.value), used.then(|| json!({})));

        // Many small parts, of which five are written.
        let many = Projector::saving_as("a", 11);
        for _ in 0..10 {
            seq += 1;
            apply(&many, &old, of(seq), seq).await;
        }
        let held = hubs[0].hold_text(&slot(free[5]));
        seq += 1;
        let mut old_save = Box::pin(apply(&many, &old, of(seq), seq));
        tokio::select! {
            () = &mut old_save => panic!("it wrote too few parts"),
            () = held.reached.notified() => {}
        }

        // Fewer parts, and a larger one among them.
        seq += 1;
        let mut large = edit(seq);
        let text: String = (0..2_000).map(|n| sha256(&n.to_string())).collect();
        large["body"]["body"] = json!(text);
        let registered = slots(&c, "a").await;
        let last = free.iter().rfind(|&&n| n < registered).unwrap();
        let emptied = hubs[1].hold_write(&slot(*last));
        let next = Projector::saving_as("a", 1);
        let mut new_save = Box::pin(apply(&next, &new, large, seq));
        tokio::select! {
            () = &mut new_save => panic!("it emptied nothing"),
            () = emptied.reached.notified() => {}
        }
        // Held at its second part.
        let second = hubs[1].hold_text(&slot(free[1]));
        emptied.open.notify_one();
        tokio::select! {
            () = &mut new_save => panic!("it wrote no second part"),
            () = second.reached.notified() => {}
        }
        let staged = kept(&bus, &c).await;
        held.open.notify_one();
        old_save.await;
        assert_eq!(kept(&bus, &c).await, staged, "{used}");
        second.open.notify_one();
        new_save.await;
        let now = named(&c, "a").await;
        assert_eq!(get(&c, "picture.head.a").await["through"], seq);
        assert!(
            staged.1 <= before + now.1,
            "{staged:?}, {before} and {now:?}"
        );
        assert_eq!(kept(&bus, &c).await, now, "{used}");
        assert_eq!(saved_folds(&c).await, ["a"]);
    }
}

// The one before goes on where the next one has removed a text, and has not yet said that the
// slot is empty. It is held as it makes the empty slot, or as it writes its text.
#[tokio::test]
async fn a_save_that_was_overtaken_writes_no_text_where_one_was_just_removed() {
    for at_text in [false, true] {
        let (bus, c) = context();
        let hubs = [(); 2].map(|()| rejection::RejectOnce::new(c.hub.clone()));
        let [old, new] = [0, 1].map(|n| Ctx {
            unit: "state".into(),
            hub: hubs[n].clone(),
        });
        apply(&Projector::saving_as("a", 1), &c, edit(1), 1).await;
        let slot = format!("{PARTS}a.{}", slots(&c, "a").await);
        assert!(c.hub.doc_get(&slot).await.unwrap().is_none());
        let held = if at_text {
            hubs[0].hold_text(&slot)
        } else {
            hubs[0].hold_write(&slot)
        };
        let p = Projector::saving_as("a", 1);
        let mut old_save = Box::pin(apply(&p, &old, edit(2), 2));
        tokio::select! {
            () = &mut old_save => panic!("it wrote no part"),
            () = held.reached.notified() => {}
        }

        let next = Projector::saving_as("a", 1);
        apply(&next, &new, edit(3), 3).await;
        assert!(get(&c, &slot["doc.state.".len()..]).await["zstd"].is_string());
        let emptied = hubs[1].hold_write(&slot);
        let mut new_save = Box::pin(apply(&next, &new, edit(4), 4));
        tokio::select! {
            () = &mut new_save => panic!("it emptied nothing"),
            () = emptied.reached.notified() => {}
        }
        assert!(c.hub.doc_get(&slot).await.unwrap().is_none());
        let before = kept(&bus, &c).await;
        held.open.notify_one();
        old_save.await;
        assert_eq!(kept(&bus, &c).await, before, "{at_text}");
        // It stays so where the cleanup ends here.
        drop(new_save);
        drop(next);
        assert_eq!(get(&c, "picture.head.a").await["through"], 4);
        apply(&Projector::saving_as("a", 1), &c, edit(5), 5).await;
        assert_eq!(kept(&bus, &c).await, named(&c, "a").await, "{at_text}");
    }
}

#[tokio::test]
async fn a_save_replaces_a_head_that_is_no_object() {
    for broken in [
        json!([1]),
        // The fields of a head, in their order.
        json!(["epoch", 1, 1, false, false, {}, {}, []]),
        json!("text"),
        json!(null),
        json!({"saving":1}),
    ] {
        let (bus, c) = context();
        let p = Projector::saving_as("a", 1);
        apply(&p, &c, edit(1), 1).await;
        overwrite(&c, "picture.head.a", broken.clone()).await;
        apply(&p, &c, edit(2), 2).await;
        assert_eq!(get(&c, "picture.head.a").await["through"], 2, "{broken}");
        assert_eq!(kept(&bus, &c).await, named(&c, "a").await, "{broken}");
        // Another fold that writes asks for a comparison of a head that it did not read.
        overwrite(&c, "picture.head.a", broken.clone()).await;
        apply(&Projector::saving_as("b", 1), &c, edit(3), 3).await;
        apply(&Projector::saving_as("a", 1), &c, edit(4), 4).await;
        assert_eq!(get(&c, "picture.head.a").await["through"], 4, "{broken}");
    }
}

#[tokio::test]
async fn a_save_goes_on_with_a_cleanup_that_was_cut_short() {
    let (bus, c) = context();
    let counted = rejection::RejectOnce::new(c.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    let p = Projector::saving_as("a", 1);
    apply(&p, &held, edit(1), 1).await;
    let removal = counted.hold_removal(&format!("{PARTS}a.0"));
    let mut save = Box::pin(apply(&p, &held, edit(2), 2));
    tokio::select! {
        () = &mut save => panic!("it removed nothing"),
        () = removal.reached.notified() => {}
    }
    drop(save);
    drop(p);
    assert_eq!(get(&c, "picture.head.a").await["through"], 2);
    assert!(kept(&bus, &c).await.0 > named(&c, "a").await.0);
    apply(&Projector::saving_as("a", 1), &c, edit(3), 3).await;
    assert_eq!(kept(&bus, &c).await, named(&c, "a").await);
}

#[tokio::test]
async fn the_parts_of_a_discarded_picture_go_with_the_next_save() {
    let (bus, c) = context();
    let p = Projector::saving_as("a", 1);
    for seq in 1..=3 {
        apply(&p, &c, edit(seq), seq).await;
    }
    overwrite(&c, "picture.head.a", json!({"discarded":true})).await;
    // This one reads everything, and its picture takes the first slots.
    apply(&Projector::saving_as("a", 1), &c, edit(4), 4).await;
    let (parts, bytes) = named(&c, "a").await;
    assert!(slots(&c, "a").await > parts as u64);
    assert_eq!(kept(&bus, &c).await, (parts, bytes));
}

// While a save is under way, the picture before it is whole and the new parts are beside it.
#[tokio::test]
async fn a_save_that_is_cut_short_leaves_at_most_two_pictures() {
    let (bus, c) = context();
    let counted = rejection::RejectOnce::new(c.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    apply(&Projector::saving_as("a", 1), &c, edit(1), 1).await;
    let (_, before) = named(&c, "a").await;
    let first = slots(&c, "a").await;
    for seq in 2..=12 {
        // All but the last of the new parts are written, each time.
        let p = Projector::saving_as("a", 1);
        let last = format!("{PARTS}a.{}", first + 1);
        let write = counted.hold_text(&last);
        let mut save = Box::pin(apply(&p, &held, edit(seq), seq));
        tokio::select! {
            () = &mut save => panic!("it wrote no second part"),
            () = write.reached.notified() => {}
        }
        drop(save);
        assert_whole(&c, "a").await;
        let (_, bytes) = kept(&bus, &c).await;
        assert!(bytes <= 2 * before + 2_000, "{seq}: {bytes} and {before}");
    }
    apply(&Projector::saving_as("a", 1), &c, edit(13), 13).await;
    assert_eq!(kept(&bus, &c).await, named(&c, "a").await);
}

#[tokio::test]
async fn two_saves_of_one_process_are_the_minutes_of_the_rules_apart() {
    let (bus, c, clock) = timed();
    let rules = json!({"state":{"save_events":2,"save_minutes":10}});
    let writer = bus.connect("rules");
    writer.doc_create("doc.rules.rules", rules).await.unwrap();
    let p = Projector::default();
    let through = async || get(&c, HEAD).await["through"].as_u64().unwrap();
    for seq in 1..=8 {
        apply(&p, &c, edit(seq), seq).await;
        if seq >= 2 {
            assert_eq!(through().await, 2, "{seq}");
        }
    }
    clock.advance(chrono::Duration::minutes(10));
    apply(&p, &c, edit(9), 9).await;
    assert_eq!(through().await, 9);
    // The time alone is no reason.
    clock.advance(chrono::Duration::minutes(10));
    apply(&p, &c, edit(10), 10).await;
    assert_eq!(through().await, 9);
    apply(&p, &c, edit(11), 11).await;
    assert_eq!(through().await, 11);
}

#[tokio::test]
async fn a_thousand_saves_of_two_folds_in_turn_leave_no_more_keys_than_two_of_each() {
    let (bus, c) = context();
    let both = ["a", "b"].map(|fold| Projector::saving_as(fold, 1));
    let mut after_four = 0;
    for seq in 1..=1_000 {
        apply(&both[seq as usize % 2], &c, edit(seq), seq).await;
        if seq == 4 {
            after_four = keys_ever(&bus);
        }
    }
    assert_eq!(saved_folds(&c).await, ["a", "b"]);
    assert!(usable(&c, "a").await && usable(&c, "b").await);
    let keys = keys_ever(&bus);
    println!("two folds: {after_four} keys after 4 saves, {keys} after 1,000");
    assert!(keys <= after_four, "{keys} and {after_four}");
}

// The one before still writes a part as the one after it, of the same fold, uses that slot.
#[tokio::test]
async fn a_writer_that_was_replaced_spoils_no_part_of_the_next() {
    for first_writes in [true, false] {
        let (_, c) = context();
        let counted = rejection::RejectOnce::new(c.hub.clone());
        let held = Ctx {
            unit: "state".into(),
            hub: counted.clone(),
        };
        let of = || Projector::saving_as("a", 1);
        let before = of();
        apply(&before, &held, edit(1), 1).await;
        let next = format!("{PARTS}a.{}", slots(&c, "a").await);
        let write = counted.hold_write(&next);
        // Both have read that the slot is free. Only one write can come first.
        let other = rejection::RejectOnce::new(c.hub.clone());
        let after = Ctx {
            unit: "state".into(),
            hub: other.clone(),
        };
        let mut old_save = Box::pin(apply(&before, &held, edit(2), 2));
        tokio::select! {
            () = &mut old_save => panic!("it wrote no part"),
            () = write.reached.notified() => {}
        }
        let later = other.hold_write(&next);
        let second = of();
        let mut new_save = Box::pin(apply(&second, &after, edit(3), 3));
        tokio::select! {
            () = &mut new_save => panic!("it wrote no part"),
            () = later.reached.notified() => {}
        }
        write.open.notify_one();
        later.open.notify_one();
        if first_writes {
            old_save.await;
            new_save.await;
        } else {
            new_save.await;
            old_save.await;
        }
        assert_eq!(get(&c, "picture.head.a").await["through"], 3);
        assert_eq!(saved_folds(&c).await, ["a"], "{first_writes}");
        entries(&counted);
        apply(&of(), &held, edit(4), 4).await;
        let read: BTreeSet<_> = entries(&counted).into_iter().collect();
        assert_eq!(read, [4].into(), "{first_writes}");
    }
}

// A writer drops the picture of a fold as that fold takes over and saves again.
#[tokio::test]
async fn a_fold_that_saves_again_loses_nothing_to_the_writer_that_dropped_it() {
    for held_at in ["head.a", "a.0"] {
        let (_, c) = context();
        let counted = rejection::RejectOnce::new(c.hub.clone());
        let held = Ctx {
            unit: "state".into(),
            hub: counted.clone(),
        };
        let of = |fold: &str| Projector::saving_as(fold, 1);
        apply(&of("a"), &c, issue(101), 1).await;
        apply(&of("b"), &c, issue(102), 2).await;
        let removal = counted.hold_removal(&format!("{PARTS}{held_at}"));
        let third = of("c");
        tokio::join!(apply(&third, &held, issue(103), 3), async {
            removal.reached.notified().await;
            apply(&of("a"), &c, issue(104), 4).await;
            removal.open.notify_one();
        });
        assert!(usable(&c, "a").await, "{held_at}");
        assert_eq!(saved_folds(&c).await, ["a", "c"], "{held_at}");
    }
}

/// Have the pictures as a build left them that named a part by its digest.
async fn as_before(c: &Ctx) {
    let remove = async |key: &str| {
        let doc = c.hub.doc_get(key).await.unwrap().unwrap();
        c.hub.doc_delete(key, doc.revision).await.unwrap();
    };
    for fold in saved_folds(c).await {
        let name = format!("picture.head.{fold}");
        let mut head = get(c, &name).await;
        let digests = head.as_object_mut().unwrap().remove("digests").unwrap();
        for section in head["sections"].as_array_mut().unwrap() {
            for part in section["parts"].as_array_mut().unwrap() {
                let text = get(c, &format!("picture.{}", part.as_str().unwrap())).await;
                *part = digests[part.as_str().unwrap()].clone();
                let key = format!("{PARTS}{}", part.as_str().unwrap());
                if c.hub.doc_get(&key).await.unwrap().is_none() {
                    c.hub.doc_create(&key, text).await.unwrap();
                }
            }
        }
        overwrite(c, &name, head).await;
        for key in c.hub.doc_keys(&format!("{PARTS}{fold}.")).await.unwrap() {
            remove(&key).await;
        }
    }
    remove(&format!("doc.state.{FOLDS}")).await;
    c.hub
        .doc_create(&format!("{PARTS}mark"), json!({}))
        .await
        .unwrap();
    written_before(c).await;
}

/// As if a build that knows no slots was the last writer.
async fn written_before(c: &Ctx) {
    let mut writer = get(c, "event.writer").await;
    writer.as_object_mut().unwrap().remove("parts").unwrap();
    overwrite(c, "event.writer", writer).await;
}

/// The stored keys of parts that are in no slot.
async fn old_parts(c: &Ctx) -> Vec<String> {
    let mut keys = c.hub.doc_keys(PARTS).await.unwrap();
    keys.retain(|key| !key[PARTS.len()..].contains('.') && !key.ends_with(".folds"));
    keys
}

fn of_pictures(hub: &rejection::RejectOnce) -> usize {
    let lists = lists(hub).into_iter();
    lists.filter(|list| list.contains("picture")).count()
}

async fn stray(c: &Ctx, name: &str) {
    let key = format!("{PARTS}{name}");
    c.hub.doc_create(&key, json!({"text":""})).await.unwrap();
}

#[tokio::test]
async fn a_picture_with_parts_named_by_digest_is_read_once_more_and_its_parts_go() {
    let (_, c, clock) = timed();
    let counted = rejection::RejectOnce::new(c.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    let of = || Projector::saving_as("a", 1);
    apply(&of(), &c, issue(101), 1).await;
    apply(&of(), &c, issue(102), 2).await;
    as_before(&c).await;
    let parts = old_parts(&c).await;
    assert!(parts.len() > 3, "{parts:?}");

    apply(&of(), &held, issue(103), 3).await;
    let calls = counted.take_reads();
    let first = "event.00000000000000000001";
    assert!(!calls.iter().any(|call| call.ends_with(first)));
    // The build from before is still writing, for as long as nobody can tell.
    clock.advance(a_day() - an_hour());
    stray(&c, "1").await;
    apply(&of(), &held, issue(104), 4).await;
    assert_eq!(old_parts(&c).await.len(), parts.len() + 1);
    assert_eq!(of_pictures(&counted), 0);

    clock.advance(an_hour());
    apply(&of(), &held, issue(105), 5).await;
    assert_eq!(of_pictures(&counted), 1);
    // The removal is cut short, and goes on with no other list.
    counted.arm(&format!("delete:{}", parts[2]));
    apply(&of(), &held, issue(106), 6).await;
    assert!(counted.fired());
    assert!(!old_parts(&c).await.is_empty());
    for seq in 7..=8 {
        apply(&of(), &held, issue(100 + seq), seq).await;
        assert_eq!(old_parts(&c).await, [""; 0]);
        assert_eq!(saved_folds(&c).await, ["a"]);
    }
    clock.advance(a_day());
    apply(&of(), &held, issue(109), 9).await;
    assert_eq!(of_pictures(&counted), 0);

    // A build from before writes again, after a way back. Nothing is listed until a day
    // after that.
    written_before(&c).await;
    stray(&c, "0").await;
    for (seq, lists) in [(10, 0), (11, 1), (12, 0)] {
        apply(&of(), &held, issue(100 + seq), seq).await;
        assert_eq!(of_pictures(&counted), lists, "{seq}");
        clock.advance(a_day());
    }
    assert_eq!(old_parts(&c).await, [""; 0]);
}

#[tokio::test]
async fn the_parts_of_an_earlier_build_stay_as_long_as_its_picture_is_kept() {
    let (_, c, clock) = timed();
    let counted = rejection::RejectOnce::new(c.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    let of = |fold: &str| Projector::saving_as(fold, 1);
    apply(&of("old"), &c, issue(101), 1).await;
    as_before(&c).await;
    let new = of("new");
    apply(&new, &held, issue(102), 2).await;
    // That build was still writing as it was replaced.
    stray(&c, "1").await;
    clock.advance(a_day());
    for seq in 3..=5 {
        apply(&new, &held, issue(100 + seq), seq).await;
        assert!(usable(&c, "old").await);
        assert_whole(&c, "old").await;
    }
    assert_eq!(saved_folds(&c).await, ["new", "old"]);
    let left = old_parts(&c).await;
    assert!(left.len() > 3 && !left.contains(&format!("{PARTS}1")));
    assert!(!left.contains(&format!("{PARTS}mark")));
    apply(&of("newer"), &held, issue(106), 6).await;
    assert_eq!(saved_folds(&c).await, ["new", "newer"]);
    assert_eq!(old_parts(&c).await, [""; 0]);
    assert!(get(&c, FOLDS).await["left"].is_null());
    assert_eq!(of_pictures(&counted), 1);
}

// An earlier build comes back after the list. It names a part that the list has, and stops
// before it removes what it does not know.
#[tokio::test]
async fn an_earlier_build_that_comes_back_keeps_the_listed_parts_that_it_names() {
    let (_, c, clock) = timed();
    let of = |fold: &str| Projector::saving_as(fold, 1);
    apply(&of("new"), &c, issue(101), 1).await;
    let part = sha256("a part");
    let key = format!("{PARTS}{part}");
    let value = json!({"text":"a part"});
    c.hub.doc_create(&key, value).await.unwrap();
    clock.advance(a_day());
    apply(&of("new"), &c, issue(102), 2).await;
    assert!(get(&c, FOLDS).await["left"].is_object());

    let head = json!({
        "epoch": get(&c, "event.writer").await["epoch"],
        "through": 2,
        "entries": 2,
        "sections": [{"name":"rest","parts":[part]}],
    });
    let older = format!("{PARTS}head.older");
    c.hub.doc_create(&older, head).await.unwrap();
    written_before(&c).await;
    for seq in 3..=4 {
        apply(&of("new"), &c, issue(100 + seq), seq).await;
        assert_whole(&c, "older").await;
    }
    clock.advance(a_day());
    for seq in 5..=7 {
        apply(&of("new"), &c, issue(100 + seq), seq).await;
        assert_eq!(saved_folds(&c).await, ["new", "older"]);
    }
    // They go together.
    apply(&of("newer"), &c, issue(108), 8).await;
    assert_eq!(saved_folds(&c).await, ["new", "newer"]);
    assert_eq!(old_parts(&c).await, [""; 0]);
}

// Another writer takes over as one lists, or as one removes what the list names.
#[tokio::test]
async fn two_writers_that_remove_old_parts_lose_none_of_their_names() {
    for listing in [true, false] {
        let (_, c, clock) = timed();
        let counted = rejection::RejectOnce::new(c.hub.clone());
        let held = Ctx {
            unit: "state".into(),
            hub: counted.clone(),
        };
        let of = |fold: &str| Projector::saving_as(fold, 1);
        apply(&of("old"), &c, issue(101), 1).await;
        as_before(&c).await;
        let first = of("new");
        apply(&first, &c, issue(102), 2).await;
        clock.advance(a_day());
        stray(&c, "1").await;
        let mut seq = 3;
        if !listing {
            apply(&first, &c, issue(103), 3).await;
            seq = 4;
        }
        // It owns the writer's document up to here.
        let write = if listing {
            counted.hold_write(&format!("{PARTS}left.0"))
        } else {
            counted.hold_removal(&format!("{PARTS}1"))
        };
        let mut before = Box::pin(apply(&first, &held, issue(100 + seq), seq));
        tokio::select! {
            () = &mut before => panic!("it came to no old part"),
            () = write.reached.notified() => {}
        }
        let second = of("new");
        for seq in seq + 1..=seq + 2 {
            apply(&second, &c, issue(100 + seq), seq).await;
        }
        let known = get(&c, FOLDS).await;
        assert!(known["left"].is_object() && known["list_from"].is_null());
        write.open.notify_one();
        before.await;
        assert_eq!(get(&c, FOLDS).await, known, "{listing}");
        assert_eq!(saved_folds(&c).await, ["new", "old"]);
        assert!(!old_parts(&c).await.is_empty());
        // The picture of the earlier build goes, and its parts with it.
        for seq in seq + 3..=seq + 4 {
            apply(&of("newer"), &c, issue(100 + seq), seq).await;
        }
        assert_eq!(saved_folds(&c).await, ["new", "newer"], "{listing}");
        assert_eq!(old_parts(&c).await, [""; 0], "{listing}");
    }
}

#[tokio::test]
async fn a_lost_document_of_old_names_makes_the_next_save_list_again() {
    let (_, c, clock) = timed();
    let p = Projector::saving_as("a", 1);
    apply(&p, &c, issue(101), 1).await;
    stray(&c, "1").await;
    clock.advance(a_day());
    apply(&p, &c, issue(102), 2).await;
    overwrite(&c, "picture.left.0", json!({})).await;
    for seq in 3..=5 {
        assert_eq!(old_parts(&c).await.len(), 1);
        apply(&p, &c, issue(100 + seq), seq).await;
    }
    assert_eq!(old_parts(&c).await, [""; 0]);
}

#[tokio::test]
async fn more_old_parts_than_a_document_can_name_are_removed_after_one_list() {
    let (_, c, clock) = timed();
    let names = 17_000;
    for n in 0..names {
        stray(&c, &format!("{n:064x}")).await;
    }
    let most = hgl_ai_kit::hub::nats::MAX_DOC_BYTES;
    assert!(names * 67 > most);
    let counted = rejection::RejectOnce::new(c.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    let p = Projector::saving_as("a", 1);
    apply(&p, &held, issue(101), 1).await;
    clock.advance(a_day());
    apply(&p, &held, issue(102), 2).await;
    for n in 0..2 {
        let names = get(&c, &format!("picture.left.{n}")).await;
        assert!(names.to_string().len() < most);
    }
    counted.arm(&format!("delete:{PARTS}{:064x}", 12_000));
    apply(&p, &held, issue(103), 3).await;
    assert!(counted.fired());
    apply(&p, &held, issue(104), 4).await;
    assert_eq!(old_parts(&c).await, [""; 0]);
    assert_eq!(saved_folds(&c).await, ["a"]);
    assert_eq!(of_pictures(&counted), 1);
}

// The first save of a new fold ends as it makes its head. Another fold then saves.
#[tokio::test]
async fn a_head_of_a_first_save_that_was_cut_short_is_found_without_a_list() {
    let (_, c, clock) = timed();
    let counted = rejection::RejectOnce::new(c.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    let of = |fold: &str| Projector::saving_as(fold, 1);
    apply(&of("a"), &c, issue(101), 1).await;
    let head = format!("{PARTS}head.b");
    counted.lose_answer(&head);
    apply(&of("b"), &held, issue(102), 2).await;
    assert!(c.hub.doc_get(&head).await.unwrap().is_some());
    lists(&counted);
    let a = of("a");
    apply(&a, &held, issue(103), 3).await;
    assert!(c.hub.doc_get(&head).await.unwrap().is_none());
    assert_eq!(saved_folds(&c).await, ["a"]);

    // It is made only now: the request was still under way.
    c.hub
        .doc_create(&head, json!({"discarded":true}))
        .await
        .unwrap();
    clock.advance(an_hour());
    apply(&a, &held, issue(104), 4).await;
    assert!(c.hub.doc_get(&head).await.unwrap().is_none());
    // As late as that, it is looked for once more.
    assert!(get(&c, FOLDS).await["gone"]["b"].is_i64());
    clock.advance(an_hour());
    apply(&a, &held, issue(105), 5).await;
    let folds = get(&c, FOLDS).await;
    assert!(folds["slots"]["b"].is_null() && folds["gone"]["b"].is_null());
    assert_eq!(of_pictures(&counted), 0);
}

// A rebuild writes the writer's document too, and is no build from before.
#[tokio::test]
async fn a_rebuild_makes_no_list_of_the_parts() {
    let (_, c) = context();
    let counted = rejection::RejectOnce::new(c.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    let p = Projector::saving_as("a", 1);
    apply(&p, &held, issue(101), 1).await;
    for key in ["task.demo.101", "thread.demo.101"] {
        let done = rebuild_key(&p, &held, &format!("doc.state.{key}"), 9).await;
        assert!(matches!(done, hgl_ai_kit::WayOutcome::Done(_)), "{done:?}");
    }
    of_pictures(&counted);
    apply(&p, &held, issue(102), 2).await;
    assert_eq!(get(&c, "picture.head.a").await["through"], 2);
    assert_eq!(of_pictures(&counted), 0);
}

#[tokio::test]
async fn each_of_two_folds_resumes_its_own_picture_and_a_third_removes_the_older() {
    let (_, c) = context();
    let (_, whole) = context();
    // What an earlier build left is no picture.
    let legacy = json!({"fold":"old","through":1,"entries":1,"sections":[]});
    let key = "doc.state.picture.head";
    c.hub.doc_create(key, legacy).await.unwrap();
    let counted = rejection::RejectOnce::new(c.hub.clone());
    let c = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    let one = Projector::default();
    // Each line is a restart: the fold, the first entry that it reads, and the
    // folds that have a picture after it.
    for (n, (fold, from, kept)) in [
        ("a", 1, vec!["a"]),
        ("a", 2, vec!["a"]),
        ("b", 1, vec!["a", "b"]),
        ("a", 3, vec!["a", "b"]),
        ("b", 4, vec!["a", "b"]),
        ("b", 6, vec!["a", "b"]),
        ("c", 1, vec!["b", "c"]),
        ("b", 7, vec!["b", "c"]),
        // Its own is gone, so it reads everything again.
        ("a", 1, vec!["a", "b"]),
    ]
    .into_iter()
    .enumerate()
    {
        let seq = n as u64 + 1;
        let event = issue(100 + seq);
        entries(&counted);
        apply(&Projector::saving_as(fold, 1), &c, event.clone(), seq).await;
        let read: BTreeSet<_> = entries(&counted).into_iter().collect();
        assert_eq!(read, (from..=seq).collect(), "{fold} at {seq}");
        assert_eq!(saved_folds(&c).await, kept, "{fold} at {seq}");
        apply(&one, &whole, event, seq).await;
        assert_eq!(picture(&c).await, picture(&whole).await, "{fold} at {seq}");
    }
}

#[tokio::test]
async fn health_names_the_unfinished_event_that_keeps_the_picture_unsaved() {
    let (bus, c) = context();
    let p = Projector::saving_every(1);
    bus.cut("doc.state.task.hgl-ai.2399", 0);
    let assign = example("evt.coordinator.decision.v2", "assign");
    let stuck = p.handle(&c, &msg(assign.clone(), 1)).await;
    assert!(matches!(stuck, Handled::Stuck(_)));
    apply(&p, &c, example("evt.forge.pr.v1", "read"), 2).await;
    let told = p.checks(&c).await;
    let warning = told.iter().find(|c| c.name == "saved picture").unwrap();
    assert!(warning.line().contains("place 1 "), "{}", warning.line());
    apply(&p, &c, assign, 1).await;
    let told = p.checks(&c).await;
    assert!(told.iter().all(|c| c.name != "saved picture"));
    assert!(get(&c, HEAD).await["entries"].is_u64());
}

#[tokio::test]
async fn regression_stop_before_ack_reads_only_the_committed_tail() {
    let (bus, c) = context();
    let mut first = start_with(c.hub.clone(), Projector::saving_every(1))
        .await
        .unwrap();
    let prefix = give(&bus, &mut first, issue(1), 1).await;
    first.stop().await.unwrap();
    let v = issue(2);
    let place = bus.inject("evt.forge.issue", serde_json::to_vec(&v).unwrap());
    let message = c
        .hub
        .fetch(v["env"]["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        Projector::default().handle(&c, &message).await,
        Handled::Done
    );
    let counted = rejection::RejectOnce::new(c.hub.clone());
    let mut service = start_with(counted.clone(), Projector::default())
        .await
        .unwrap();
    service
        .wait(|s| s.handled.iter().any(|(p, _, _)| p == &place))
        .await;
    service.stop().await.unwrap();
    let read = entries(&counted);
    assert!(!read.contains(&prefix), "{read:?}");
    assert_eq!(
        read.iter().filter(|&&seq| seq == place.seq).count(),
        2,
        "{read:?}"
    );
}

#[tokio::test]
async fn regression_corrupt_part_is_replaced_on_first_restart() {
    let (_, c) = context();
    apply(&Projector::saving_every(1), &c, issue(101), 1).await;
    let head = get(&c, HEAD).await;
    let section = head["sections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "threads/demo/2")
        .unwrap();
    let key = format!("picture.{}", section["parts"][0].as_str().unwrap());
    overwrite(&c, &key, json!({"text":"wrong"})).await;
    let counted = rejection::RejectOnce::new(c.hub.clone());
    for first in [true, false] {
        start_with(counted.clone(), Projector::default())
            .await
            .unwrap()
            .stop()
            .await
            .unwrap();
        assert_eq!(entries(&counted).contains(&1), first);
    }
}

#[tokio::test]
async fn invalid_rules_warn_without_stopping_startup_or_heartbeats() {
    let Expiry {
        bus,
        c,
        clock,
        rules,
        rev,
    } = expiry().await;
    let issue = example("evt.forge.issue.v1", "closed");
    let mut service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
    give(&bus, &mut service, issue, 1).await;
    service.stop().await.unwrap();
    clock.advance(chrono::Duration::minutes(5));
    let bad = rules
        .doc_update("doc.rules.rules", json!({"queue_priority":true}), rev)
        .await
        .unwrap();
    let p = Projector::default();
    let mut service = start_with(c.hub.clone(), p.clone()).await.unwrap();
    let warns = |checks: Vec<hgl_ai_kit::Check>| {
        checks
            .iter()
            .any(|check| check.detail.contains("invalid rules"))
    };
    assert!(warns(p.checks(&c).await));
    let heartbeat = example("evt.bridge.host.v1", "host");
    let place = give(&bus, &mut service, heartbeat.clone(), 2).await;
    assert_eq!(get(&c, "host.host-a").await["folded"]["place"], place);
    assert!(get(&c, "timeline.hgl-ai.2385").await["done_at"].is_string());
    assert!(warns(p.checks(&c).await));
    rules
        .doc_update("doc.rules.rules", json!({}), bad)
        .await
        .unwrap();
    give(&bus, &mut service, heartbeat, 3).await;
    assert!(!warns(p.checks(&c).await));
    assert!(
        c.hub
            .doc_get("doc.state.timeline.hgl-ai.2385")
            .await
            .unwrap()
            .is_none()
    );
    service.stop().await.unwrap();
}

#[tokio::test]
async fn health_answers_while_retention_restores_the_index() {
    for reopen in [true, false] {
        let Expiry {
            bus,
            c,
            clock,
            rules,
            rev,
        } = expiry().await;
        bus.only("req.*.health", &["operator"]);
        let p = Projector::default();
        let mut service = start_with(c.hub.clone(), p.clone()).await.unwrap();
        let first = give(
            &bus,
            &mut service,
            example("evt.forge.issue.v1", "closed"),
            1,
        )
        .await;
        clock.advance(chrono::Duration::minutes(5));
        let heartbeat = example("evt.bridge.host.v1", "host");
        give(&bus, &mut service, heartbeat.clone(), 2).await;
        let event = if reopen {
            example("evt.forge.issue.v1", "opened")
        } else {
            rules
                .doc_update("doc.rules.rules", json!({"timeline_kept":"1h"}), rev)
                .await
                .unwrap();
            heartbeat
        };
        let gate = bus.gate(&format!("get:doc.state.event.{first:020}"));
        let (place, ()) = tokio::join!(give(&bus, &mut service, event, 3), async {
            gate.reached().await;
            let reason = if reopen {
                "task reopened"
            } else {
                "retention was extended"
            };
            assert!(p.checks(&c).await[0].detail.contains(reason));
            let check = health(&bus.connect("operator")).await;
            assert_eq!(check["level"], "warn");
            let detail = check["detail"].as_str().unwrap();
            assert!(
                detail.contains("given-3 at EVT") && detail.contains("timeline"),
                "{detail}"
            );
            gate.open();
        });
        assert!(place > first);
        assert_eq!(health(&bus.connect("operator")).await["level"], "ok");
        service.stop().await.unwrap();
    }
}

#[tokio::test]
async fn reopening_with_invalid_rules_restores_only_the_reopened_timeline() {
    let Expiry {
        c,
        clock,
        rules,
        rev,
        ..
    } = expiry().await;
    let p = Projector::default();
    let mut closed = example("evt.forge.issue.v1", "closed");
    apply(&p, &c, closed.clone(), 1).await;
    closed["body"]["number"] = json!(2386);
    apply(&p, &c, closed, 2).await;
    clock.advance(chrono::Duration::minutes(5));
    apply(&p, &c, issue(102), 3).await;
    let first = "doc.state.timeline.hgl-ai.2385";
    let other = "doc.state.timeline.hgl-ai.2386";
    for key in [first, other] {
        assert!(c.hub.doc_get(key).await.unwrap().is_none());
    }
    rules
        .doc_update("doc.rules.rules", json!({"queue_priority":true}), rev)
        .await
        .unwrap();
    apply(&p, &c, example("evt.forge.issue.v1", "opened"), 4).await;
    let restored = c.hub.doc_get(first).await.unwrap().unwrap();
    assert_eq!(restored.value["rows"].as_array().unwrap().len(), 2);
    assert!(
        p.checks(&c)
            .await
            .iter()
            .any(|check| check.detail.contains("invalid rules"))
    );
    assert!(c.hub.doc_get(other).await.unwrap().is_none());
}

/// The documents, without the index, the saved pictures and the service's own.
async fn documents(c: &Ctx) -> BTreeMap<String, Value> {
    let docs = c.hub.doc_list("doc.state.", 8).await.unwrap();
    let apart = |name: &str| {
        let own = ["event.", "picture.", "alive."];
        own.iter()
            .any(|of| name["doc.state.".len()..].starts_with(of))
    };
    let docs = docs.into_iter().filter(|doc| !apart(&doc.name));
    docs.map(|doc| (doc.name, doc.value)).collect()
}

// `near` decides which events a full read folds with no document of a task.
#[tokio::test]
async fn a_full_read_gives_what_event_by_event_gives() {
    let (_, live) = context();
    let p = Projector::default();
    let examples = example_events(|name| name.starts_with("evt."));
    let examples: Vec<_> = examples.map(|(_, m)| m.to_json()).collect();
    // These fill parts of a timeline and of a thread that then gets shorter.
    let large = (1..=5).flat_map(|n| [whole::dropped_note(n), whole::comment(n)]);
    let mut shorter = whole::comment(4);
    shorter["body"]["body"] = json!("b");
    let events = examples.iter().cloned().chain(large).chain([shorter]);
    let events = events.chain(examples.iter().cloned()).chain([issue(9_001)]);
    for (seq, event) in (1..).zip(events) {
        p.handle(&live, &msg(event, seq)).await;
    }
    let index = live.hub.doc_list("doc.state.event.", 8).await.unwrap();
    assert!(index.len() > 100, "{}", index.len());
    let docs = documents(&live).await;
    let mut pictures = Vec::new();
    for near in [1, 40, 1_000_000] {
        let (bus, c) = context();
        let rules = json!({"timeline_kept":"9999d","state":{"near":near}});
        let of_rules = bus.connect("rules");
        of_rules.doc_create("doc.rules.rules", rules).await.unwrap();
        for doc in index.iter().filter(|d| !d.name.ends_with(".writer")) {
            c.hub
                .doc_create(&doc.name, doc.value.clone())
                .await
                .unwrap();
        }
        let p = Projector::saving_as("whole", 1);
        let running = hgl_ai_state::start_with(c.hub.clone(), p).await.unwrap();
        running.stop().await.unwrap();
        let found = documents(&c).await;
        for (key, doc) in &docs {
            assert_eq!(found.get(key), Some(doc), "{near}: {key}");
        }
        let more: Vec<_> = found
            .keys()
            .filter(|key| !docs.contains_key(*key))
            .collect();
        assert!(more.is_empty(), "{near}: {more:?}");
        let head = c.hub.doc_get("doc.state.picture.head.whole").await;
        let mut picture = head.unwrap().unwrap().value["sections"].take();
        // `near` also decides how many copies for late links there are.
        let sections = picture.as_array_mut().unwrap();
        sections
            .retain(|s| s["name"] != "docs" && !s["name"].as_str().unwrap().starts_with("point/"));
        pictures.push(picture);
    }
    assert!(docs.contains_key("doc.state.timeline.demo.20.3"));
    assert!(docs.contains_key("doc.state.thread.demo.17.2"));
    // A part is named by its digest.
    assert_eq!(pictures[0], pictures[2]);
    assert_eq!(pictures[1], pictures[2]);
}
