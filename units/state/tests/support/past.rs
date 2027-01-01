//! Old events in parts: each read gives what it gives from the index alone. Nothing in the
//! unit moves events yet, so [`move_events`] does here what a move is to do.
use super::*;
use hgl_ai_kit::{Doc, Hub, clock::ScriptedClock};
use hgl_ai_state::{
    BesideReads, Shown,
    past::{self, Moved, Row},
};
use saved::{entries, example_events, issue};
use std::{collections::BTreeSet, ops::RangeInclusive};

/// State on a hub of its own, whose clock goes on by a minute for each event: an entry
/// whose time came from a later write would show.
struct Side {
    bus: MemoryHub,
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
    Side { bus, clock, c, hub }
}
impl Side {
    async fn give(&self, p: &Projector, m: &Message) -> Handled {
        self.clock.advance(chrono::Duration::minutes(1));
        p.handle(&self.c, m).await
    }
    async fn doc(&self, key: &str) -> Option<Doc> {
        self.c.hub.doc_get(key).await.unwrap()
    }
    async fn index(&self) -> Vec<u64> {
        index_of(self.c.hub.as_ref()).await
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

/// As [`move_in`], and forgets what was read for it.
async fn move_events(
    side: &Side,
    named: &[Row],
    parts: &[RangeInclusive<u64>],
    keep: &[u64],
) -> Vec<Row> {
    let rows = move_in(side.c.hub.as_ref(), named, parts, keep).await;
    side.hub.take_reads();
    rows
}
/// Move what the index has in each of `parts`, after what `named` has, in the order that a
/// move is to have: the parts, the mark, and then the keys. Those in `keep` stay in the
/// index too, and the mark says so. Gives the rows that it names now.
pub async fn move_in(
    hub: &dyn Hub,
    named: &[Row],
    parts: &[RangeInclusive<u64>],
    keep: &[u64],
) -> Vec<Row> {
    let old = hub.doc_get(past::MARK).await.unwrap();
    let index = index_of(hub).await;
    let mut rows = named.to_vec();
    let mut gone = Vec::new();
    for places in parts {
        let mut entries = Vec::new();
        for place in index.iter().filter(|place| places.contains(place)) {
            let doc = hub.doc_get(&index_key(*place)).await.unwrap().unwrap();
            // None: a pending one stays.
            if let Some(entry) = Moved::of(&doc).unwrap() {
                entries.push(entry);
                gone.push((*place, doc));
            }
        }
        rows.push(store(hub, &entries).await);
    }
    let listed = |field: &str| -> Vec<u64> {
        let places = old.as_ref().map(|doc| doc.value[field].clone());
        places
            .and_then(|places| serde_json::from_value(places).ok())
            .unwrap_or_default()
    };
    let moved = |place: &u64| gone.iter().any(|(at, _)| at == place);
    let through = rows.last().unwrap().last;
    let first = gone[0].0;
    let mut alone = listed("alone");
    alone.retain(|place| !moved(place));
    let among = |place: &&u64| (first..=through).contains(*place) && !moved(place);
    alone.extend(index.iter().filter(among));
    // Each of its parts, as a stop can leave any of their keys.
    let mut twice = listed("twice");
    twice.retain(|place| index.contains(place));
    twice.extend(gone.iter().map(|(place, _)| *place));
    name(hub, &rows, alone, twice).await;
    for (_, doc) in gone.iter().filter(|(place, _)| !keep.contains(place)) {
        hub.doc_delete(&doc.name, doc.revision).await.unwrap();
    }
    rows
}
/// The places that the index has a key for.
async fn index_of(hub: &dyn Hub) -> Vec<u64> {
    let keys = hub.doc_keys("doc.state.event.").await.unwrap();
    let places = keys
        .iter()
        .filter_map(|k| k.rsplit('.').next()?.parse().ok());
    places.collect()
}
/// It is named after its first place.
async fn store(hub: &dyn Hub, entries: &[Moved]) -> Row {
    let (doc, row) = past::part(&format!("{}.1", entries[0].place), entries).unwrap();
    hub.doc_create(&row.key(), doc).await.unwrap();
    row
}
async fn name(hub: &dyn Hub, rows: &[Row], alone: Vec<u64>, twice: Vec<u64>) {
    let [alone, twice] = [alone, twice].map(|places| {
        let places: BTreeSet<_> = places.into_iter().collect();
        places.into_iter().collect()
    });
    let mark = past::mark(rows.to_vec(), alone, twice).unwrap();
    match hub.doc_get(past::MARK).await.unwrap() {
        Some(old) => hub.doc_update(past::MARK, mark, old.revision).await,
        None => hub.doc_create(past::MARK, mark).await,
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
        move_events(&moved, &[], &parts, if stays { &keep } else { &[] }).await;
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
        let wanted = [0, 25, 45].map(|n| format!("doc.state.past.{}.1", at(n)));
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
            move_events(&moved, &[], &[1..=2, 3..=5], &[]).await;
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
    let rows = move_events(&moved, &[], &[1..=1, 2..=3], &[]).await;
    assert_eq!(
        (&rows[0].retried, &rows[1].skips),
        (&vec![(1, 3)], &vec![3])
    );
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
    move_events(&side, &[], &[1..=1, 2..=2], &[]).await;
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
        let rows = move_events(&side, &[], &[1..=2, 3..=5], &[]).await;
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

/// The documents that a start reads and lists before its `up`, and those that it writes,
/// without the kit's `alive`. What it fetches from EVT is not among them. Its picture ends
/// inside the last but one of `parts` parts. The last entry of the index is pending, as after a stop.
async fn requests_of_a_start(parts: u64) -> (Vec<String>, Vec<String>) {
    let side = side();
    let tick = |seq: u64| msg(example("evt.scheduler.tick.v1", "slot"), seq);
    // An event a part, but the fourth and the last two have three. The fourth has none at 5.
    let first = parts + 2;
    let mut rows = Vec::new();
    let mut named = Vec::new();
    let moved = |seq: u64| Moved {
        place: seq,
        revision: seq,
        at: "2026-12-31T00:00:00Z".into(),
        message: tick(seq).to_json(),
        retried_after: None,
    };
    for seq in (1..first).filter(|seq| !(5..=7).contains(seq)) {
        let places: &[u64] = if seq == 4 { &[4, 6, 7] } else { &[seq] };
        let entries: Vec<_> = places.iter().map(|&place| moved(place)).collect();
        rows.push(store(side.c.hub.as_ref(), &entries).await);
        if rows.len() == 1_000 {
            let (doc, row) = past::list(&format!("{seq}.1"), &rows).unwrap();
            side.c.hub.doc_create(&row.key(), doc).await.unwrap();
            named.push(row);
            rows.clear();
        }
    }
    named.append(&mut rows);
    name(side.c.hub.as_ref(), &named, Vec::new(), vec![4, 6, 7]).await;
    let saving = Projector::saving_every(1);
    let silent = Projector::saving_every(1_000_000);
    for seq in first..first + 7 {
        let p = if seq < first + 2 { &saving } else { &silent };
        assert_eq!(side.give(p, &tick(seq)).await, Handled::Done);
    }
    assert_eq!(get(&side.c, HEAD).await["through"], first + 1);
    let last_two = [first..=first + 2, first + 3..=first + 5];
    // A move stopped before its deletes: of the one the mark tells, of the other its row.
    for seq in [4, 6, 7, first - 5] {
        let left = json!({"message":tick(seq).to_json(),"at":"2026-12-31T00:00:00Z"});
        side.c.hub.doc_create(&index_key(seq), left).await.unwrap();
    }
    move_events(&side, &named, &last_two, &[]).await;
    let tail = json!({"message":tick(first + 7).to_json(),"pending":true});
    let tail_key = index_key(first + 7);
    side.c.hub.doc_create(&tail_key, tail).await.unwrap();

    side.hub.take_reads();
    let before = side.bus.writes().len();
    let up = side.bus.gate("publish:evt.state.up");
    let (service, (reads, writes)) = tokio::join!(hgl_ai_state::start(side.c.hub.clone()), async {
        up.reached().await;
        let mut reads = side.hub.take_reads();
        reads.retain(|r| r.starts_with("doc.") || r.starts_with("list:"));
        let writes = side.bus.writes().split_off(before).into_iter();
        let mut writes: Vec<_> = writes.map(|w| w.name).collect();
        writes.retain(|w| w.starts_with("doc.") && !w.starts_with("doc.state.alive."));
        up.open();
        (reads, writes)
    });
    let service = service.unwrap();
    service.stop().await.unwrap();
    // It saved what it read, and left the last entry.
    assert_eq!(get(&side.c, HEAD).await["through"], first + 6);
    (reads, writes)
}

#[tokio::test]
async fn a_start_with_a_fitting_picture_opens_two_parts_of_1_000_and_of_10_000() {
    let (few, many) = tokio::join!(requests_of_a_start(1_000), requests_of_a_start(10_000));
    for (parts, (reads, _)) in [(1_000, &few), (10_000, &many)] {
        let opened = reads.iter().filter(|r| r.starts_with("doc.state.past"));
        let wanted = [parts + 2, parts + 5].map(|n| format!("doc.state.past.{n}.1"));
        assert_eq!(opened.cloned().collect::<Vec<_>>(), wanted);
    }
    let count = |(reads, writes): &(Vec<String>, Vec<String>)| (reads.len(), writes.len());
    println!(
        "reads and writes of a start: {:?}, {:?}",
        count(&few),
        count(&many)
    );
    assert_eq!(count(&few), count(&many));
}

/// An index that has the same events as `side`, and never moved one.
async fn unmoved(events: &[(Value, u64)]) -> Side {
    let side = side();
    for (v, seq) in events {
        let p = Projector::saving_every(1);
        assert_eq!(side.give(&p, &msg(v.clone(), *seq)).await, Handled::Done);
    }
    side
}

fn issues(places: RangeInclusive<u64>) -> Vec<(Value, u64)> {
    places.map(|seq| (issue(10 + seq), seq)).collect()
}

#[tokio::test]
async fn an_instance_that_lost_the_writer_makes_no_entry_of_a_moved_event() {
    // The removal of the key that it made is cut off, or not.
    for cut in [false, true] {
        let events = issues(1..=7);
        let index = unmoved(&events).await;
        let side = side();
        let stale = Projector::saving_every(1);
        for (v, seq) in &events[..3] {
            side.give(&stale, &msg(v.clone(), *seq)).await;
        }
        let writer = Projector::saving_every(1);
        for (v, seq) in &events[3..] {
            side.give(&writer, &msg(v.clone(), *seq)).await;
        }
        let good = picture(&side.c).await;
        move_events(&side, &[], &[1..=2, 3..=6], &[]).await;
        // It knows of no event after the third.
        let again = msg(events[4].0.clone(), 5);
        if cut {
            side.bus.cut(&index_key(5), 1);
            let handled = side.give(&stale, &again).await;
            assert!(matches!(handled, Handled::Stuck(_)), "{handled:?}");
            assert_eq!(side.index_value(5).await["pending"], true);
            // No read takes the key that is left for the event.
            let other = Projector::saving_as("another", 1);
            let round = other.read_beside(side.c.hub.as_ref()).await.unwrap();
            assert_eq!((round.added, round.waits), (7, None));
            let start = hgl_ai_state::start(side.c.hub.clone()).await.unwrap();
            start.stop().await.unwrap();
            assert_eq!(task_rows(&side).await, task_rows(&index).await);
        }
        assert_eq!(side.give(&stale, &again).await, Handled::Done);
        assert_eq!(side.index().await, [7], "{cut}");
        if !cut {
            assert_eq!(picture(&side.c).await, good);
        }
        assert_eq!(task_rows(&side).await, task_rows(&index).await);
        let mark = side.doc(past::MARK).await.unwrap().value;
        assert!(mark["alone"].is_null(), "{mark}");
    }
}
/// What the issues give: the `up` of a start changes other documents.
async fn task_rows(side: &Side) -> BTreeMap<String, Value> {
    let mut all = picture(&side.c).await;
    all.retain(|key, _| !key.starts_with("doc.state.unit.") && !key.starts_with("doc.state.host."));
    all
}

#[tokio::test]
async fn an_event_that_moves_while_it_is_given_again_is_known() {
    // What is held up then, and whether by the writer itself. For that one the event has
    // moved before, and the delete of its key is all that is still to come.
    for (held, writes, other) in [
        // It looks for the event, and then makes the key.
        ("create", false, false),
        // With no mark yet, the key is read only after the conflict.
        ("get", false, false),
        ("create", true, false),
        // Another event comes at that place.
        ("create", true, true),
    ] {
        let case = format!("{held} {writes} {other}");
        let side = side();
        let writer = Projector::saving_every(1);
        for (v, seq) in issues(1..=6) {
            side.give(&writer, &msg(v, seq)).await;
        }
        let good = picture(&side.c).await;
        let parts = [1..=2, 3..=4];
        if writes {
            move_events(&side, &[], &parts, &[2]).await;
        }
        let gate = side.bus.gate(&format!("{held}:{}", index_key(2)));
        let fresh = Projector::saving_every(1);
        let p = if writes { &writer } else { &fresh };
        let again = msg(issue(if other { 99 } else { 12 }), 2);
        let (handled, ()) = tokio::join!(side.give(p, &again), async {
            gate.reached().await;
            if writes {
                let doc = side.doc(&index_key(2)).await.unwrap();
                let hub = &side.c.hub;
                hub.doc_delete(&doc.name, doc.revision).await.unwrap();
            } else {
                move_events(&side, &[], &parts, &[]).await;
            }
            gate.open();
        });
        match handled {
            Handled::Stuck(why) if other => assert!(why.contains("EVT place reused"), "{why}"),
            handled => assert_eq!((handled, other), (Handled::Done, false), "{case}"),
        }
        assert_eq!(side.index().await, [5, 6], "{case}");
        assert_eq!(picture(&side.c).await, good, "{case}");
    }
}

#[tokio::test]
async fn a_late_event_that_moved_is_missed_by_no_picture_from_before() {
    let mut events = issues(1..=2);
    events.extend(issues(4..=6));
    let side = side();
    let first = Projector::saving_every(1);
    for (v, seq) in &events {
        side.give(&first, &msg(v.clone(), *seq)).await;
    }
    move_events(&side, &[], std::slice::from_ref(&(1..=1)), &[]).await;
    // Another fold writes: the third comes late, and moves with those around it. The
    // second is there twice.
    let other = Projector::saving_as("another", 1);
    for (v, seq) in issues(3..=3).into_iter().chain(issues(7..=7)) {
        assert_eq!(side.give(&other, &msg(v, seq)).await, Handled::Done);
    }
    let first_row = side.doc(past::MARK).await.unwrap().value["rows"].clone();
    let named: Vec<Row> = serde_json::from_value(first_row).unwrap();
    move_events(&side, &named, &[2..=3, 4..=5], &[2]).await;
    assert_eq!(get(&side.c, HEAD).await["entries"], 5);
    let next = Projector::saving_every(1);
    assert_eq!(side.give(&next, &msg(issue(18), 8)).await, Handled::Done);
    let head = get(&side.c, HEAD).await;
    assert_eq!((&head["through"], &head["entries"]), (&json!(8), &json!(8)));
    let index = unmoved(&issues(1..=8)).await;
    let keys = |all: BTreeMap<String, Value>| all.into_keys().collect::<Vec<_>>();
    assert_eq!(keys(picture(&side.c).await), keys(picture(&index.c).await));
}

/// Another fold writes while the picture of the first stays as it is, and the third event is
/// late. A move is under way: it has read the index without that event.
#[tokio::test]
async fn a_late_event_during_a_move_is_missed_by_no_picture_from_before() {
    // Whether the move reads the mark after the event is in `alone`, and lists before its
    // key is there. And whether an event has moved before.
    for (named_first, moved_before) in [(false, false), (false, true), (true, false), (true, true)]
    {
        let case = format!("{named_first} {moved_before}");
        let side = side();
        let first = Projector::saving_every(1);
        for (v, seq) in issues(1..=2).into_iter().chain(issues(4..=6)) {
            side.give(&first, &msg(v, seq)).await;
        }
        let named = if moved_before {
            move_events(&side, &[], std::slice::from_ref(&(1..=1)), &[]).await
        } else {
            Vec::new()
        };
        let next = if moved_before { 2..=4 } else { 1..=4 };
        let late = msg(issue(13), 3);
        let other = Projector::saving_as("another", 1);
        if named_first {
            let making = side.bus.gate(&format!("create:{}", index_key(3)));
            let (handled, ()) = tokio::join!(side.give(&other, &late), async {
                making.reached().await;
                move_events(&side, &named, std::slice::from_ref(&next), &[]).await;
                if !moved_before {
                    // There was no mark when it looked. It makes the key, and stops before
                    // it can add that to the mark.
                    side.bus.cut(past::MARK, 0);
                }
                making.open();
            });
            assert_eq!(handled == Handled::Done, moved_before, "{case}");
            let mark = side.doc(past::MARK).await.unwrap().value;
            assert_eq!(mark["alone"].is_null(), !moved_before, "{case}");
        } else {
            let read = side.doc(past::MARK).await;
            assert_eq!(side.give(&other, &late).await, Handled::Done, "{case}");
            if let Some(read) = read {
                // The one that it would write names no third event.
                let hub = &side.c.hub;
                let stale = hub.doc_update(past::MARK, read.value, read.revision).await;
                assert!(stale.is_err(), "{case}");
            }
            // So it begins again, and the event moves too.
            move_events(&side, &named, std::slice::from_ref(&next), &[]).await;
        }
        let in_index: &[u64] = if named_first { &[3, 5, 6] } else { &[5, 6] };
        assert_eq!(side.index().await, in_index, "{case}");
        // No further move has put anything right.
        assert_eq!(get(&side.c, HEAD).await["entries"], 5);
        let p = Projector::saving_every(1);
        assert_eq!(side.give(&p, &msg(issue(17), 7)).await, Handled::Done);
        if named_first && !moved_before {
            // The old picture did not fit, and none is saved while an entry is pending.
            assert!(get(&side.c, HEAD).await["entries"].is_null(), "{case}");
            assert_eq!(side.give(&p, &late).await, Handled::Done, "{case}");
        }
        assert_eq!(get(&side.c, HEAD).await["entries"], 7, "{case}");
        let index = unmoved(&issues(1..=7)).await;
        let keys = |all: BTreeMap<String, Value>| all.into_keys().collect::<Vec<_>>();
        assert_eq!(keys(picture(&side.c).await), keys(picture(&index.c).await));
    }
}

#[tokio::test]
async fn a_skip_takes_the_moved_event_and_not_a_pending_one_in_its_place() {
    let side = side();
    for (v, seq) in issues(1..=4) {
        let p = Projector::saving_every(1);
        assert_eq!(side.give(&p, &msg(v, seq)).await, Handled::Done);
    }
    move_events(&side, &[], &[1..=1, 2..=3], &[]).await;
    // An instance that was not the writer stopped before it saw that the place is taken.
    let value = json!({"message":msg(issue(99), 2).to_json(),"pending":true});
    side.c.hub.doc_create(&index_key(2), value).await.unwrap();
    let p = Projector::saving_every(1);
    let skip = msg(skip_of(2, "skip"), 5);
    assert_eq!(side.give(&p, &skip).await, Handled::Done);
    let unit = get(&side.c, "unit.state").await.to_string();
    let wire = |v: Value| msg(v, 2).to_json().to_string();
    assert!(unit.contains(&wire(issue(12))), "{unit}");
    assert!(!unit.contains(&wire(issue(99))), "{unit}");
}

#[tokio::test]
async fn a_second_skip_of_a_moved_event_does_not_need_its_part_at_a_start() {
    let side = side();
    let record = |mut v: Value, id: &str| {
        v["body"]["request"] = json!(id);
        v
    };
    for (v, seq) in [
        (issue(11), 1),
        (issue(12), 2),
        (skip_of(1, "skip"), 3),
        (issue(11), 1),
        (skip_of(1, "unskip"), 4),
        (record(skip_of(1, "skip"), "second"), 5),
        (issue(13), 6),
    ] {
        let p = Projector::saving_every(1);
        assert_eq!(side.give(&p, &msg(v, seq)).await, Handled::Done, "{seq}");
    }
    let rows = move_events(&side, &[], &[1..=2, 3..=4], &[]).await;
    assert_eq!(rows[0].retried, [(1, 3)]);
    for row in &rows {
        let doc = side.doc(&row.key()).await.unwrap();
        side.c
            .hub
            .doc_delete(&doc.name, doc.revision)
            .await
            .unwrap();
    }
    side.hub.take_reads();
    let p = Projector::saving_every(1);
    assert_eq!(side.give(&p, &msg(issue(14), 7)).await, Handled::Done);
    assert!(side.opened().is_empty());
}

#[tokio::test]
async fn a_part_read_beside_the_writer_takes_one_turn() {
    let side = side();
    let writer = Projector::saving_as("old", 1);
    for seq in 1..=8 {
        side.give(&writer, &msg(issue(10 + seq), seq)).await;
    }
    move_events(&side, &[], &[1..=3, 4..=6], &[]).await;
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
        let side = side();
        let p = Projector::saving_every(1);
        for seq in 1..=100 {
            side.give(&p, &msg(issue(10 + seq), seq)).await;
        }
        let good = picture(&side.c).await;
        let gate = side.bus.gate(point);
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
                move_events(&side, &[], &[1..=40, 41..=95], &[]).await;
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
