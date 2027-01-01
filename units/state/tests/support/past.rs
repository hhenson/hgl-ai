//! Old events in parts: each read gives what it gives from the index alone. Nothing in the
//! unit moves events yet, so [`move_events`] does here what a move is to do.
use super::*;
use hgl_ai_kit::{Doc, clock::ScriptedClock};
use hgl_ai_state::{
    BesideReads, Shown,
    past::{self, Moved, Row},
};
use saved::{entries, example_events, issue};
use std::ops::RangeInclusive;

/// State on a hub of its own, whose clock goes on by a minute for each event: an entry
/// whose time came from a later write would show.
struct Side {
    clock: ScriptedClock,
    c: Ctx,
    hub: Arc<rejection::RejectOnce>,
}
fn side() -> Side {
    let (bus, clock) = MemoryHub::scripted();
    let hub = rejection::RejectOnce::new(Arc::new(bus.connect("state")));
    let c = Ctx {
        unit: "state".into(),
        hub: hub.clone(),
    };
    Side { clock, c, hub }
}
impl Side {
    async fn give(&self, p: &Projector, m: &Message) -> Handled {
        self.clock.advance(chrono::Duration::minutes(1));
        p.handle(&self.c, m).await
    }
    async fn doc(&self, key: &str) -> Option<Doc> {
        self.c.hub.doc_get(key).await.unwrap()
    }
    /// The places that the index has a key for.
    async fn index(&self) -> Vec<u64> {
        let keys = self.c.hub.doc_keys("doc.state.event.").await.unwrap();
        let places = keys
            .iter()
            .filter_map(|k| k.rsplit('.').next()?.parse().ok());
        places.collect()
    }
    /// What the saved picture of this fold has, without the time of its epoch.
    async fn saved(&self) -> Value {
        let mut head = get(&self.c, HEAD).await;
        head.as_object_mut().unwrap().remove("epoch");
        assert!(head["through"].is_u64());
        head
    }
    /// The parts and directories read since the last call.
    fn opened(&self) -> Vec<String> {
        let reads = self.hub.take_reads().into_iter();
        reads.filter(|r| r.starts_with("doc.state.past")).collect()
    }
}

fn index_key(place: u64) -> String {
    format!("doc.state.event.{place:020}")
}

/// Each of `parts` is the places of a part. The keys in `keep` stay in the index too.
async fn move_events(side: &Side, parts: &[RangeInclusive<u64>], keep: &[u64]) -> Vec<Row> {
    let index = side.index().await;
    let mut rows = Vec::new();
    let mut gone = Vec::new();
    for places in parts {
        let mut entries = Vec::new();
        for place in index.iter().filter(|place| places.contains(place)) {
            let doc = side.doc(&index_key(*place)).await.unwrap();
            entries.extend(Moved::of(&doc).unwrap());
            gone.push((*place, doc));
        }
        rows.push(store(side, &entries, rows.len()).await);
    }
    name(side, &rows).await;
    for (_, doc) in gone.iter().filter(|(place, _)| !keep.contains(place)) {
        side.c
            .hub
            .doc_delete(&doc.name, doc.revision)
            .await
            .unwrap();
    }
    side.hub.take_reads();
    rows
}
async fn store(side: &Side, entries: &[Moved], n: usize) -> Row {
    let (doc, row) = past::part(&format!("{n}.1"), entries).unwrap();
    side.c.hub.doc_create(&row.key(), doc).await.unwrap();
    row
}
async fn name(side: &Side, rows: &[Row]) {
    let mark = past::mark(rows).unwrap();
    match side.doc(past::MARK).await {
        Some(old) => side.c.hub.doc_update(past::MARK, mark, old.revision).await,
        None => side.c.hub.doc_create(past::MARK, mark).await,
    }
    .unwrap();
}

/// The good examples that state takes, at the places that they have in the contracts' order.
async fn history(side: &Side, p: &Projector, upto: usize) -> Vec<Message> {
    let of = |name: &str| name.starts_with("evt.") || name == "override-record.v1.examples";
    let mut taken = Vec::new();
    for (_, m) in example_events(of) {
        if taken.len() < upto && side.give(p, &m).await == Handled::Done {
            taken.push(m);
        }
    }
    assert_eq!(taken.len(), upto);
    taken
}

#[tokio::test]
async fn a_history_gives_the_same_from_the_index_and_from_parts() {
    // Whether a picture is saved in the middle, and the keys that stay though they moved.
    for (picture_at, stays) in [
        (None, false),
        (None, true),
        (Some(40), false),
        (Some(40), true),
    ] {
        let (index, moved) = (side(), side());
        let mut last = 0;
        for side in [&index, &moved] {
            let taken = history(side, &Projector::saving_every(1_000_000), 60).await;
            last = taken[59].place.seq;
            if let Some(n) = picture_at {
                // As a program that stopped there left it.
                let fresh = self::side();
                history(&fresh, &Projector::saving_every(n as u64), n).await;
                copy_picture(&fresh, side).await;
                assert_eq!(get(&side.c, HEAD).await["entries"], 40);
            }
        }
        let places = moved.index().await;
        let at = |n: usize| places[n];
        // Entry 40 is the picture's last, inside the second part.
        let parts = [at(0)..=at(24), at(25)..=at(44), at(45)..=at(54)];
        let keep = [at(3), at(30), at(42), at(50)];
        move_events(&moved, &parts, if stays { &keep } else { &[] }).await;
        let left = moved.index().await;
        assert_eq!(left.len(), if stays { 9 } else { 5 });
        let next = msg(issue(9_001), last + 1);
        for side in [&index, &moved] {
            side.hub.take_reads();
            let p = Projector::saving_every(1);
            assert_eq!(side.give(&p, &next).await, Handled::Done);
        }
        let case = format!("{picture_at:?} {stays}");
        let opened = moved.opened();
        let wanted = ["0.1", "1.1", "2.1"].map(|n| format!("doc.state.past.{n}"));
        let from = if picture_at.is_some() { 1 } else { 0 };
        assert_eq!(opened, wanted[from..], "{case}");
        assert_eq!(picture(&index.c).await, picture(&moved.c).await, "{case}");
        assert_eq!(index.saved().await, moved.saved().await, "{case}");
        assert_eq!(moved.saved().await["entries"], 61, "{case}");
    }
}

/// The saved picture of `from` in `to`, which has the same events.
async fn copy_picture(from: &Side, to: &Side) {
    for key in from.c.hub.doc_keys("doc.state.picture.").await.unwrap() {
        let mut value = from.doc(&key).await.unwrap().value;
        if value["epoch"].is_string() {
            value["epoch"] = get(&to.c, "event.writer").await["epoch"].clone();
            // The documents are of later events.
            value["compare"] = json!(true);
        }
        to.c.hub.doc_create(&key, value).await.unwrap();
    }
}

fn skip_of(place: u64, way: &str) -> Value {
    let mut v = example("override-record.v1", "skip-done");
    v["env"]["kind"] = json!("evt.state.override");
    v["body"]["item"]["id"] = json!(format!("event-{place}"));
    v["body"]["way"] = json!(way);
    v["body"]["request"] = json!(format!("{way}-{place}"));
    v
}

#[tokio::test]
async fn a_skip_an_unskip_a_late_link_and_a_delivery_again_of_moved_events() {
    let head = "a".repeat(40);
    let mut review = example("evt.forge.review.v1", "changes-with-text");
    review["env"]["about"] = json!({"repo":"demo","pr":18,"head":head});
    let mut link = forge_pr_at("opened", &head);
    link["env"]["about"]["issue"] = json!(17);
    let before = [
        (issue(17), 1),
        (issue(12), 2),
        (review.clone(), 3),
        (issue(13), 5),
        (issue(14), 6),
    ];
    // Each with the keys that the index has more than without it.
    let cases = [
        ("again", vec![(issue(12), 2), (issue(15), 7)], vec![7]),
        (
            "skip",
            vec![(skip_of(2, "skip"), 7), (issue(15), 8)],
            vec![7, 8],
        ),
        (
            "unskip",
            vec![
                (skip_of(2, "skip"), 7),
                (issue(12), 2),
                (issue(15), 8),
                (skip_of(2, "unskip"), 9),
                // Known in the index again.
                (issue(12), 2),
            ],
            vec![2, 7, 8, 9],
        ),
        ("late link", vec![(link, 7), (issue(15), 8)], vec![7, 8]),
        ("earlier place", vec![(issue(15), 4)], vec![4]),
    ];
    for (name, after, more) in cases {
        // A new program for each event, or one that goes on.
        for restarts in [false, true] {
            let (index, moved) = (side(), side());
            let mut programs = Vec::new();
            for side in [&index, &moved] {
                let p = Projector::saving_every(1);
                for (v, seq) in &before {
                    assert_eq!(side.give(&p, &msg(v.clone(), *seq)).await, Handled::Done);
                }
                programs.push(p);
            }
            move_events(&moved, &[1..=2, 3..=5], &[]).await;
            for (n, (v, seq)) in after.iter().enumerate() {
                for (side, p) in [&index, &moved].into_iter().zip(&mut programs) {
                    if restarts {
                        *p = Projector::saving_every(1);
                    }
                    let handled = side.give(p, &msg(v.clone(), *seq)).await;
                    assert_eq!(handled, Handled::Done, "{name} {n}");
                }
                let (a, b) = (picture(&index.c).await, picture(&moved.c).await);
                assert_eq!(a, b, "{name} {n} {restarts}");
                let heads = [&index, &moved].map(|side| get(&side.c, HEAD));
                let [a, b] = futures::future::join_all(heads).await.try_into().unwrap();
                for field in ["through", "entries", "sections"] {
                    assert_eq!(a[field], b[field], "{name} {n} {restarts}");
                }
            }
            let mut left = vec![6];
            left.extend(&more);
            left.sort_unstable();
            assert_eq!(moved.index().await, left, "{name}");
            for &place in &more {
                let [a, b] = [&index, &moved].map(|side| side.index_value(place));
                assert_eq!(a.await, b.await, "{name} {place}");
            }
        }
    }
}
impl Side {
    async fn index_value(&self, place: u64) -> Value {
        self.doc(&index_key(place)).await.unwrap().value
    }
}

#[tokio::test]
async fn an_event_that_was_given_again_moves_with_that() {
    let (index, moved) = (side(), side());
    let events = [
        (issue(11), 1),
        (issue(12), 2),
        (skip_of(1, "skip"), 3),
        (issue(13), 4),
        // Its record has not come.
        (issue(11), 1),
    ];
    for side in [&index, &moved] {
        for (v, seq) in &events {
            let p = Projector::saving_every(1);
            assert_eq!(side.give(&p, &msg(v.clone(), *seq)).await, Handled::Done);
        }
    }
    let rows = move_events(&moved, &[1..=1, 2..=3], &[]).await;
    assert_eq!((&rows[0].retried, &rows[1].skips), (&vec![1], &vec![3]));
    for (v, seq) in [(issue(14), 5), (skip_of(1, "unskip"), 6), (issue(15), 7)] {
        for side in [&index, &moved] {
            let p = Projector::saving_every(1);
            assert_eq!(side.give(&p, &msg(v.clone(), seq)).await, Handled::Done);
        }
        assert_eq!(picture(&index.c).await, picture(&moved.c).await, "{seq}");
    }
    assert_eq!(
        index.saved().await["through"],
        moved.saved().await["through"]
    );
}

#[tokio::test]
async fn a_place_taken_by_another_event_is_refused_after_a_move_too() {
    let side = side();
    let p = Projector::saving_every(1);
    for seq in 1..=3 {
        side.give(&p, &msg(issue(10 + seq), seq)).await;
    }
    move_events(&side, &[1..=1, 2..=2], &[]).await;
    let other = side.give(&p, &msg(issue(99), 1)).await;
    let Handled::Stuck(why) = other else {
        panic!("{other:?}")
    };
    assert!(why.contains("EVT place reused"), "{why}");
    assert_eq!(side.index().await, [3]);
}

#[tokio::test]
async fn a_part_that_is_missing_or_changed_fails_only_the_reads_that_need_it() {
    for fault in ["missing", "changed", "version"] {
        let side = side();
        let p = Projector::saving_every(1);
        for seq in 1..=6 {
            side.give(&p, &msg(issue(10 + seq), seq)).await;
        }
        let rows = move_events(&side, &[1..=2, 3..=5], &[]).await;
        let key = rows[0].key();
        let doc = side.doc(&key).await.unwrap();
        let mut value = doc.value.clone();
        match fault {
            "missing" => side.c.hub.doc_delete(&key, doc.revision).await.unwrap(),
            _ => {
                if fault == "changed" {
                    let data = value["data"].as_str().unwrap();
                    let (a, b) = data.split_at(40);
                    let other = if b.starts_with('A') { "B" } else { "A" };
                    value["data"] = json!(format!("{a}{other}{}", &b[1..]));
                } else {
                    value["v"] = json!(2);
                }
                let hub = &side.c.hub;
                hub.doc_update(&key, value, doc.revision).await.unwrap();
            }
        }
        // The picture covers it.
        side.hub.take_reads();
        let next = msg(issue(17), 7);
        let p = Projector::saving_every(1);
        assert_eq!(side.give(&p, &next).await, Handled::Done, "{fault}");
        assert!(side.opened().is_empty(), "{fault}");

        // Another fold reads all, and a skip of a moved event too.
        let before = picture(&side.c).await;
        for (p, m) in [
            (Projector::saving_as("another", 1), msg(issue(18), 8)),
            (Projector::saving_every(1), msg(skip_of(1, "skip"), 8)),
        ] {
            let handled = side.give(&p, &m).await;
            let Handled::Stuck(why) = handled else {
                panic!("{fault}: {handled:?}")
            };
            assert!(why.contains(&key) && why.contains("EVT 1 to 2"), "{why}");
            assert_eq!(picture(&side.c).await, before, "{fault}");
            let pending = side.doc(&index_key(8)).await.unwrap();
            let hub = &side.c.hub;
            hub.doc_delete(&pending.name, pending.revision)
                .await
                .unwrap();
        }
        let start = hgl_ai_state::start_with(side.c.hub.clone(), Projector::saving_as("new", 1));
        let why = start.await.err().unwrap().to_string();
        assert!(why.contains(&key), "{why}");
        assert_eq!(picture(&side.c).await, before, "{fault}");
    }
}

#[tokio::test]
async fn a_version_that_does_not_know_the_mark_cannot_take_it_for_a_place() {
    // What `places` did with each name there but the writer's.
    let name = past::MARK.strip_prefix("doc.state.event.").unwrap();
    assert!(name.parse::<u64>().is_err());

    // And this one stops at a mark of a later version, or one that it cannot read.
    for mark in [json!({"v":2}), json!({"v":1,"through":2,"rows":[]})] {
        let side = side();
        side.c.hub.doc_create(past::MARK, mark).await.unwrap();
        let start = hgl_ai_state::start(side.c.hub.clone()).await;
        let why = start.err().unwrap().to_string();
        assert!(why.contains(past::MARK), "{why}");
        assert!(picture(&side.c).await.is_empty());
    }
}

/// The requests of a start whose picture ends inside the last but one of `parts` parts.
async fn requests_of_a_start(parts: u64) -> (Vec<String>, Vec<String>) {
    let side = side();
    let tick = |seq: u64| msg(example("evt.scheduler.tick.v1", "slot"), seq);
    // An event a part, and the last two parts have three.
    let first = parts - 1;
    let mut rows = Vec::new();
    let mut named = Vec::new();
    for seq in 1..first {
        let moved = Moved {
            place: seq,
            revision: seq,
            at: "2026-12-31T00:00:00Z".into(),
            message: tick(seq).to_json(),
            retried_after: None,
        };
        rows.push(store(&side, &[moved], seq as usize).await);
        if rows.len() == 1_000 {
            let (doc, row) = past::list(&format!("{seq}.1"), &rows).unwrap();
            side.c.hub.doc_create(&row.key(), doc).await.unwrap();
            named.push(row);
            rows.clear();
        }
    }
    named.append(&mut rows);
    name(&side, &named).await;
    let saving = Projector::saving_every(1);
    let silent = Projector::saving_every(1_000_000);
    for seq in first..first + 7 {
        let p = if seq < first + 2 { &saving } else { &silent };
        assert_eq!(side.give(p, &tick(seq)).await, Handled::Done);
    }
    assert_eq!(get(&side.c, HEAD).await["through"], first + 1);
    for at in [first, first + 3] {
        let mut entries = Vec::new();
        for place in at..at + 3 {
            let doc = side.doc(&index_key(place)).await.unwrap();
            entries.extend(Moved::of(&doc).unwrap());
            side.c
                .hub
                .doc_delete(&doc.name, doc.revision)
                .await
                .unwrap();
        }
        named.push(store(&side, &entries, at as usize).await);
    }
    // One of an early part came back, as an unskip leaves it.
    let back = json!({"message":tick(5).to_json(),"at":"2026-12-31T00:00:00Z"});
    side.c.hub.doc_create(&index_key(5), back).await.unwrap();
    name(&side, &named).await;
    side.hub.take_reads();
    let p = Projector::saving_every(1_000_000);
    let last = first + 7;
    assert_eq!(side.give(&p, &tick(last)).await, Handled::Done);
    let reads = side.hub.take_reads();
    let opened = reads.iter().filter(|r| r.starts_with("doc.state.past"));
    (opened.cloned().collect(), reads)
}

#[tokio::test]
async fn a_start_with_a_fitting_picture_opens_two_parts_of_1_000_and_of_10_000() {
    let (few, many) = tokio::join!(requests_of_a_start(1_000), requests_of_a_start(10_000));
    for (parts, (opened, _)) in [(1_000, &few), (10_000, &many)] {
        let wanted = [parts - 1, parts + 2].map(|n| format!("doc.state.past.{n}.1"));
        assert_eq!(*opened, wanted);
    }
    let count = |reads: &[String]| reads.len();
    println!(
        "requests of a start: {} and {}",
        count(&few.1),
        count(&many.1)
    );
    assert_eq!(count(&few.1), count(&many.1));
}

#[tokio::test]
async fn a_part_read_beside_the_writer_takes_one_turn() {
    let side = side();
    let writer = Projector::saving_as("old", 1);
    for seq in 1..=8 {
        side.give(&writer, &msg(issue(10 + seq), seq)).await;
    }
    move_events(&side, &[1..=3, 4..=6], &[]).await;
    let reads = BesideReads::new(2).unwrap();
    let reader = Projector::configured(Shown::default(), reads);
    let mut reading = Box::pin(reader.read_beside(side.c.hub.as_ref()));
    for n in 0..4 {
        if n > 0 {
            side.clock.advance(chrono::Duration::milliseconds(500));
        }
        let done = futures::poll!(&mut reading);
        let reads = side.hub.take_reads();
        let of_history = |r: &&String| r.contains(".past.") || r.contains("event.0000");
        assert_eq!(reads.iter().filter(of_history).count(), 1, "{n}: {reads:?}");
        if n == 3 {
            let std::task::Poll::Ready(round) = done else {
                panic!("not done")
            };
            assert_eq!(round.unwrap().added, 8);
        }
    }
}

#[tokio::test]
async fn events_that_move_while_they_are_listed_or_read_are_read_from_the_part() {
    // Of the second, the first 64 are read by then, and the index still has the last.
    for (point, parts) in [
        ("keys:doc.state.event.", 2),
        ("get:doc.state.event.00000000000000000001", 1),
    ] {
        let (bus, clock) = MemoryHub::scripted();
        let hub = rejection::RejectOnce::new(Arc::new(bus.connect("state")));
        let c = Ctx {
            unit: "state".into(),
            hub: hub.clone(),
        };
        let side = Side { clock, c, hub };
        let p = Projector::saving_every(1);
        for seq in 1..=100 {
            side.give(&p, &msg(issue(10 + seq), seq)).await;
        }
        let good = picture(&side.c).await;
        let gate = bus.gate(point);
        let all = Projector::saving_as("another", 1);
        let ((), ()) = tokio::join!(
            async {
                all.read_beside(side.c.hub.as_ref())
                    .await
                    .map(drop)
                    .unwrap()
            },
            async {
                gate.reached().await;
                move_events(&side, &[1..=40, 41..=95], &[]).await;
                gate.open();
            }
        );
        let head = get(&side.c, "picture.head.another").await;
        assert_eq!(
            (&head["through"], &head["entries"]),
            (&json!(100), &json!(100))
        );
        // However many keys went, each part is opened once.
        assert_eq!(side.opened().len(), parts, "{point}");
        assert_eq!(picture(&side.c).await, good);
        assert!(entries(&side.hub).is_empty());
    }
}
