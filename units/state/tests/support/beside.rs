//! The history read beside a running writer of another fold.
use super::*;
use hgl_ai_kit::clock::ScriptedClock;
use hgl_ai_state::{BesideReads, Round, Shown};
use saved::{MARK, entries, example_events, issue, lists, overwrite, saved_folds, usable};
use std::collections::BTreeSet;

/// The writer, and one that reads beside it on a connection of its own name.
fn pair() -> (MemoryHub, Ctx, Ctx, Arc<rejection::RejectOnce>) {
    let (bus, old) = context();
    let (new, counted) = standby(&bus);
    (bus, old, new, counted)
}

fn standby(bus: &MemoryHub) -> (Ctx, Arc<rejection::RejectOnce>) {
    bus.grant("standby", "doc.state.>");
    let counted = rejection::RejectOnce::new(Arc::new(bus.connect("standby")));
    let new = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    (new, counted)
}

fn of(fold: &str) -> Projector {
    Projector::saving_as(fold, 1)
}

async fn round(p: &Projector, c: &Ctx) -> Round {
    p.read_beside(c.hub.as_ref()).await.unwrap()
}

fn read(through: u64, added: u64) -> Round {
    Round {
        through,
        added,
        saved: Some(through),
        waits: None,
    }
}

async fn writer(c: &Ctx) -> hgl_ai_kit::Revision {
    let doc = c.hub.doc_get("doc.state.event.writer").await.unwrap();
    doc.unwrap().revision
}

fn only_pictures(bus: &MemoryHub) {
    let writes = bus.writes().into_iter();
    let others: BTreeSet<_> = writes
        .filter(|w| w.writer == "standby" && !w.name.starts_with("doc.state.picture."))
        .map(|w| w.name)
        .collect();
    assert!(others.is_empty(), "{others:?}");
}

#[tokio::test]
async fn the_writer_goes_on_while_another_fold_reads_and_no_event_is_lost() {
    let (bus, old, new, counted) = pair();
    let (_, whole) = context();
    let (first, one) = (of("old"), Projector::default());
    let mut review = example("evt.forge.review.v1", "changes-with-text");
    let mut link = example("evt.forge.pr.v1", "opened");
    for event in [&mut review, &mut link] {
        event["env"]["about"] = json!({"repo":"demo","pr":18,"head":"a".repeat(40)});
    }
    link["env"]["about"]["issue"] = json!(101);
    let events = [
        issue(101),
        issue(102),
        review,
        issue(103),
        // While the other reads.
        issue(101),
        link,
        // After its first round.
        issue(104),
        // After its last.
        issue(105),
        issue(102),
    ];
    let give = async |places: std::ops::RangeInclusive<u64>| {
        for seq in places {
            let event = &events[seq as usize - 1];
            apply(&first, &old, event.clone(), seq).await;
            apply(&one, &whole, event.clone(), seq).await;
        }
    };
    give(1..=4).await;
    let claimed = writer(&old).await;

    let second = of("new");
    let reading = bus.gate("get:doc.state.event.00000000000000000002");
    let (found, ()) = tokio::join!(round(&second, &new), async {
        reading.reached().await;
        give(5..=6).await;
        reading.open();
    });
    assert_eq!(found, read(4, 4));
    // The link is of an event that the first round had.
    assert_eq!(round(&second, &new).await, read(6, 2));
    give(7..=7).await;
    entries(&counted);
    assert_eq!(round(&second, &new).await, read(7, 1));
    assert_eq!(entries(&counted), [7]);
    assert_eq!(round(&second, &new).await, read(7, 0));
    // The writer never had to claim again, and has both pictures left.
    give(8..=8).await;
    assert_eq!(writer(&old).await, claimed);
    assert_eq!(saved_folds(&old).await, ["new", "old"]);
    assert!(usable(&old, "new").await && usable(&old, "old").await);
    assert_eq!(picture(&old).await, picture(&whole).await);
    only_pictures(&bus);

    // A start of the new fold reads only what came after its last round.
    entries(&counted);
    apply(&of("new"), &new, events[8].clone(), 9).await;
    apply(&one, &whole, events[8].clone(), 9).await;
    let read: BTreeSet<_> = entries(&counted).into_iter().collect();
    assert_eq!(read, [8, 9].into());
    assert_eq!(picture(&old).await, picture(&whole).await);
    // And the way back finds the picture of the old one.
    assert!(usable(&old, "old").await);
}

#[tokio::test]
async fn every_kind_of_event_read_beside_leaves_a_picture_that_fits_the_documents() {
    let (bus, old, new, counted) = pair();
    let (first, second) = (Projector::saving_as("old", 1_000), of("new"));
    let (mut last, mut taken) = (0, 0);
    for (file, m) in example_events(|name| name.starts_with("evt.")) {
        if first.handle(&old, &m).await == Handled::Done {
            last = m.place.seq;
            taken += 1;
            if taken % 10 == 0 {
                let found = round(&second, &new).await;
                assert_eq!((found.through, found.saved), (last, Some(last)), "{file}");
            }
        }
    }
    assert!(taken > 40, "{taken}");
    let found = round(&second, &new).await;
    assert_eq!((found.through, found.saved), (last, Some(last)));
    only_pictures(&bus);
    let before = picture(&old).await;
    entries(&counted);
    apply(&of("new"), &new, issue(9_001), last + 1).await;
    let read: BTreeSet<_> = entries(&counted).into_iter().collect();
    assert_eq!(read, [last + 1].into());
    let after = picture(&old).await;
    let differ: Vec<_> = before.iter().filter(|(k, v)| after[*k] != **v).collect();
    assert!(differ.is_empty(), "{differ:?}");
}

#[tokio::test]
async fn a_document_that_the_writer_folds_otherwise_is_mended_by_the_start_after() {
    let (bus, old, new, _) = pair();
    let first = of("old");
    apply(&first, &old, issue(101), 1).await;
    apply(&first, &old, issue(102), 2).await;
    let good = get(&old, "task.demo.101").await;
    let mut other = good.clone();
    other["priority"] = json!("of the old fold");
    overwrite(&old, "task.demo.101", other.clone()).await;
    assert_eq!(round(&of("new"), &new).await, read(2, 2));
    assert_eq!(get(&old, "task.demo.101").await, other);
    only_pictures(&bus);
    apply(&of("new"), &new, issue(103), 3).await;
    assert_eq!(get(&old, "task.demo.101").await, good);
}

#[tokio::test]
async fn a_document_that_the_writer_never_wrote_is_written_by_the_start_after() {
    let (_, old, new, _) = pair();
    let first = of("old");
    apply(&first, &old, issue(101), 1).await;
    apply(&first, &old, issue(102), 2).await;
    let key = "doc.state.task.demo.101";
    let good = old.hub.doc_get(key).await.unwrap().unwrap();
    old.hub.doc_delete(key, good.revision).await.unwrap();
    assert_eq!(round(&of("new"), &new).await, read(2, 2));
    assert!(old.hub.doc_get(key).await.unwrap().is_none());
    apply(&of("new"), &new, issue(103), 3).await;
    assert_eq!(get(&old, "task.demo.101").await, good.value);
}

#[tokio::test]
async fn a_retry_that_commits_after_its_epoch_began_is_not_missed() {
    let mut skip = example("override-record.v1", "skip-done");
    skip["env"]["kind"] = json!("evt.state.override");
    skip["body"]["item"]["id"] = json!("event-1");
    let mut unskip = skip.clone();
    unskip["body"]["way"] = json!("unskip");
    unskip["body"]["request"] = json!("give-again");
    let mut again = issue(101);
    again["env"]["id"] = json!("event-1");
    let again = serde_json::to_vec(&again).unwrap();
    // The index can have the same ID at a second place, which is not given again.
    let again = Message::decode(&again, Place::new("EVT", 2)).unwrap();
    for second_place in [msg(issue(102), 2), again] {
        let (bus, old, new, _) = pair();
        let (_, whole) = context();
        let (first, one) = (of("old"), Projector::default());
        let both = async |m: Message| {
            assert_eq!(first.handle(&old, &m).await, Handled::Done);
            assert_eq!(one.handle(&whole, &m).await, Handled::Done);
        };
        both(msg(issue(101), 1)).await;
        both(second_place).await;
        both(msg(skip.clone(), 3)).await;
        both(msg(issue(103), 4)).await;
        let second = of("new");
        let commit = bus.gate("put:doc.state.event.00000000000000000001");
        let ((), ()) = tokio::join!(both(msg(issue(101), 1)), async {
            commit.reached().await;
            assert_eq!(round(&second, &new).await, read(4, 4));
            commit.open();
        });
        // The saved picture is of the epoch that still holds, and without the event.
        assert!(usable(&old, "new").await);
        assert_eq!(round(&second, &new).await.waits, Some(1));
        // Also for one that begins at that picture.
        let found = round(&of("new"), &new).await;
        assert_eq!((found.added, found.waits), (4, Some(1)));
        both(msg(unskip.clone(), 5)).await;
        assert_eq!(round(&second, &new).await, read(5, 5));
        apply(&of("new"), &new, issue(105), 6).await;
        apply(&one, &whole, issue(105), 6).await;
        assert_eq!(picture(&old).await, picture(&whole).await);
    }
}

#[tokio::test]
async fn a_restart_beside_the_writer_begins_at_the_saved_picture() {
    let (bus, old, new, counted) = pair();
    let first = of("old");
    for seq in 1..=3 {
        apply(&first, &old, issue(100 + seq), seq).await;
    }
    assert_eq!(round(&of("new"), &new).await, read(3, 3));
    apply(&first, &old, issue(104), 4).await;
    entries(&counted);
    let again = of("new");
    assert_eq!(round(&again, &new).await, read(4, 1));
    assert_eq!(entries(&counted), [4]);
    // The next round is on that picture too.
    apply(&first, &old, issue(105), 5).await;
    assert_eq!(round(&again, &new).await, read(5, 1));
    assert_eq!(entries(&counted), [5]);
    // With nothing new a restart tells of the picture that it found, and writes none.
    let writes = bus.writes().len();
    assert_eq!(round(&of("new"), &new).await, read(5, 0));
    assert_eq!(bus.writes().len(), writes);
    only_pictures(&bus);
}

#[tokio::test]
async fn a_skip_during_the_reading_ends_the_picture_and_the_next_round_reads_all() {
    let mut skip = example("override-record.v1", "skip-done");
    skip["env"]["kind"] = json!("evt.state.override");
    skip["body"]["item"]["id"] = json!("event-1");
    let (bus, old, new, _) = pair();
    let first = of("old");
    for seq in 1..=3 {
        apply(&first, &old, issue(100 + seq), seq).await;
    }
    let second = of("new");
    let reading = bus.gate("get:doc.state.event.00000000000000000002");
    let (found, ()) = tokio::join!(round(&second, &new), async {
        reading.reached().await;
        apply(&first, &old, skip, 4).await;
        reading.open();
    });
    assert_eq!((found.through, found.saved), (3, None));
    assert!(!usable(&old, "new").await);
    assert_eq!(round(&second, &new).await, read(4, 4));
    assert!(usable(&old, "new").await);
    only_pictures(&bus);
}

#[tokio::test]
async fn a_save_that_fails_is_told_and_made_again_by_the_next_round() {
    let (_, old, new, counted) = pair();
    let first = of("old");
    apply(&first, &old, issue(101), 1).await;
    let second = of("new");
    assert_eq!(round(&second, &new).await, read(1, 1));
    apply(&first, &old, issue(102), 2).await;
    counted.refuse(Some("doc.state.picture.head.new"));
    let found = round(&second, &new).await;
    assert_eq!((found.through, found.saved), (2, None));
    let told = second.checks(&new).await;
    assert!(told.iter().any(|c| c.name == "saved picture"));
    counted.refuse(None);
    assert_eq!(round(&second, &new).await, read(2, 0));
    let told = second.checks(&new).await;
    assert!(told.iter().all(|c| c.name != "saved picture"));
    assert!(usable(&old, "new").await);
}

#[tokio::test]
async fn an_event_at_an_earlier_place_makes_the_next_round_read_all() {
    let (_, old, new, _) = pair();
    let first = of("old");
    apply(&first, &old, issue(101), 1).await;
    apply(&first, &old, issue(103), 3).await;
    let second = of("new");
    assert_eq!(round(&second, &new).await, read(3, 2));
    apply(&first, &old, issue(102), 2).await;
    assert_eq!(round(&second, &new).await, read(3, 3));
}

#[tokio::test]
async fn an_unfinished_event_is_waited_for_and_never_saved() {
    let (bus, old, new, counted) = pair();
    let first = of("old");
    apply(&first, &old, issue(101), 1).await;
    bus.cut("doc.state.task.demo.102", 0);
    let stuck = first.handle(&old, &msg(issue(102), 2)).await;
    assert!(matches!(stuck, Handled::Stuck(_)), "{stuck:?}");
    // As the last one it is left to a later round.
    let second = of("new");
    assert_eq!(round(&second, &new).await, read(1, 1));
    apply(&first, &old, issue(103), 3).await;
    let waiting = round(&second, &new).await;
    assert_eq!((waiting.saved, waiting.waits), (Some(1), Some(2)));
    entries(&counted);
    assert_eq!(round(&second, &new).await.waits, Some(2));
    assert_eq!(entries(&counted), [2]);
    apply(&first, &old, issue(102), 2).await;
    assert_eq!(round(&second, &new).await, read(3, 3));
}

#[tokio::test]
async fn a_writer_of_the_same_fold_saves_its_own_picture() {
    let (bus, old, new, _) = pair();
    let first = of("same");
    apply(&first, &old, issue(101), 1).await;
    let head = get(&old, "picture.head.same").await;
    let second = of("same");
    let found = round(&second, &new).await;
    assert_eq!((found.through, found.added), (1, 0));
    apply(&Projector::saving_as("same", 9), &old, issue(102), 2).await;
    assert_eq!(round(&second, &new).await.through, 2);
    assert_eq!(get(&old, "picture.head.same").await, head);
    assert!(bus.writes().iter().all(|w| w.writer != "standby"));
    // The writer itself has nothing to read beside.
    assert!(first.read_beside(old.hub.as_ref()).await.is_err());
}

#[tokio::test]
async fn the_writer_lists_the_parts_again_only_after_a_save_beside_it() {
    let (_, old, new, _) = pair();
    let counted = rejection::RejectOnce::new(old.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    let (first, second) = (of("old"), of("new"));
    apply(&first, &held, issue(101), 1).await;
    for seq in [2, 4] {
        // The second round leaves parts of the first that no head names.
        round(&second, &new).await;
        lists(&counted);
        apply(&first, &held, issue(100 + seq), seq).await;
        assert_eq!(lists(&counted), ["list:doc.state.picture."]);
        assert_eq!(saved_folds(&old).await, ["new", "old"]);
        apply(&first, &held, issue(101 + seq), seq + 1).await;
        assert_eq!(lists(&counted), [""; 0]);
        assert_eq!(saved_folds(&old).await, ["new", "old"]);
    }
}

/// Each part that the picture of `fold` names is there.
async fn assert_whole(c: &Ctx, fold: &str) {
    let head = get(c, &format!("picture.head.{fold}")).await;
    for section in head["sections"].as_array().unwrap() {
        for part in section["parts"].as_array().unwrap() {
            get(c, &format!("picture.{}", part.as_str().unwrap())).await;
        }
    }
}

#[tokio::test]
async fn the_writer_removes_no_part_that_a_picture_saved_beside_it_names() {
    for marked in [true, false] {
        a_part_is_named_after_the_list(marked).await;
    }
}

// The writer lists the parts, then the other names one of them. A build from before
// the mark writes none.
async fn a_part_is_named_after_the_list(marked: bool) {
    let events = async |p: &Projector, c: &Ctx| {
        apply(p, c, issue(101), 1).await;
        apply(p, c, issue(102), 2).await;
    };
    // What the same reading saves elsewhere: here nothing names it yet.
    let (_, there, probe, _) = pair();
    events(&of("old"), &there).await;
    apply(&of("old"), &there, issue(103), 3).await;
    // One event further than the save below, so that the writer names other parts.
    let later = json!({"message":msg(issue(104), 4).to_json(),"at":"20261231T000000Z"});
    let entry = "doc.state.event.00000000000000000004";
    there.hub.doc_create(entry, later.clone()).await.unwrap();
    round(&of("new"), &probe).await;
    let (bus, old, new, counted) = pair();
    let first = of("old");
    events(&first, &old).await;
    let mut unnamed = 0;
    for key in there.hub.doc_keys("doc.state.picture.").await.unwrap() {
        if key != MARK && !key.contains(".head.") && old.hub.doc_get(&key).await.unwrap().is_none()
        {
            let part = there.hub.doc_get(&key).await.unwrap().unwrap();
            old.hub.doc_create(&key, part.value).await.unwrap();
            unnamed += 1;
        }
    }
    assert!(unnamed > 0);
    let stray = "doc.state.picture.0";
    old.hub.doc_create(stray, json!({"text":""})).await.unwrap();

    // The list is made before the first save after a start.
    let first = of("old");
    let removing = bus.gate(&format!("get:{stray}"));
    let ((), ()) = tokio::join!(apply(&first, &old, issue(103), 3), async {
        removing.reached().await;
        old.hub.doc_create(entry, later).await.unwrap();
        counted.refuse((!marked).then_some(MARK));
        let found = round(&of("new"), &new).await;
        assert_eq!((found.through, found.saved), (4, marked.then_some(4)));
        removing.open();
    });
    assert_whole(&old, "new").await;
    assert!(old.hub.doc_get(stray).await.unwrap().is_none());
    // The next save removes the rest. Without the mark that is the next start's.
    apply(&first, &old, issue(104), 4).await;
    assert_whole(&old, "new").await;
    if !marked {
        apply(&of("old"), &old, issue(105), 5).await;
    }
    assert_eq!(saved_folds(&old).await, ["new", "old"]);
}

// The writer drops a part, writes it again over the other's use of it and drops it again.
#[tokio::test]
async fn a_part_that_an_unmarked_picture_names_outlives_the_writers_own_use_of_it() {
    let (_, old, new, counted) = pair();
    let first = of("old");
    apply(&first, &old, issue(101), 1).await;
    counted.refuse(Some(MARK));
    round(&of("new"), &new).await;
    let mut edited = issue(101);
    edited["body"]["body"] = json!("Another text.");
    for (event, seq) in [(edited.clone(), 2), (issue(101), 3), (edited, 4)] {
        apply(&first, &old, event, seq).await;
        assert_whole(&old, "new").await;
        assert_whole(&old, "old").await;
    }
}

#[tokio::test]
async fn a_part_that_the_writer_lost_the_answer_for_stays_for_an_unmarked_picture() {
    for copies in [false, true] {
        a_part_with_a_lost_answer_is_used(copies).await;
    }
}

// The writer's own write of the part had no answer, so only the part says whose it is.
// A build from before `copies` it with all that the writer wrote there.
async fn a_part_with_a_lost_answer_is_used(copies: bool) {
    let (_, old, new, counted) = pair();
    let failing = rejection::RejectOnce::new(old.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: failing.clone(),
    };
    let first = of("old");
    apply(&first, &held, issue(101), 1).await;
    let parts = async || {
        let keys = old.hub.doc_keys("doc.state.picture.").await.unwrap();
        BTreeSet::from_iter(keys)
    };
    let before = parts().await;
    failing.fail_part(0, true);
    apply(&first, &held, issue(102), 2).await;
    assert!(failing.part_failed());
    let after = parts().await;
    let lost = after.difference(&before).next().unwrap();
    let written = old.hub.doc_get(lost).await.unwrap().unwrap();

    counted.refuse(Some(MARK));
    if copies {
        counted.copy_parts();
    }
    round(&of("new"), &new).await;
    let head = get(&old, "picture.head.new").await;
    let part = lost.strip_prefix("doc.state.picture.").unwrap();
    assert!(head.to_string().contains(part));
    let used = old.hub.doc_get(lost).await.unwrap().unwrap();
    assert!(used.revision > written.revision);
    assert_eq!(used.value == written.value, copies);
    for seq in 3..=4 {
        apply(&first, &held, issue(100 + seq), seq).await;
        assert_whole(&old, "new").await;
        assert_whole(&old, "old").await;
    }
}

// Of the other folds' pictures only the furthest stays.
#[tokio::test]
async fn parts_that_a_dropped_picture_got_after_the_list_are_removed() {
    for marked in [true, false] {
        let (bus, old, new, counted) = pair();
        let (first, second) = (of("old"), of("new"));
        apply(&first, &old, issue(101), 1).await;
        round(&second, &new).await;
        let mut far = get(&old, "picture.head.old").await;
        far["through"] = json!(100);
        let key = "doc.state.picture.head.far";
        old.hub.doc_create(key, far).await.unwrap();

        let listing = bus.gate("keys:doc.state.picture.");
        let ((), ()) = tokio::join!(apply(&first, &old, issue(102), 2), async {
            listing.reached().await;
            counted.refuse((!marked).then_some(MARK));
            round(&second, &new).await;
            assert!(usable(&old, "new").await);
            listing.open();
        });
        assert!(
            old.hub
                .doc_get("doc.state.picture.head.new")
                .await
                .unwrap()
                .is_none()
        );
        apply(&first, &old, issue(103), 3).await;
        assert_eq!(saved_folds(&old).await, ["far", "old"], "{marked}");
    }
}

/// A writer with `events` in the index, and a reader of `reads` entries a second. All
/// is on one connection, whose reads are counted.
async fn limited(
    events: Vec<Value>,
    reads: i64,
) -> (
    ScriptedClock,
    Ctx,
    Arc<rejection::RejectOnce>,
    Projector,
    Projector,
) {
    let clock = ScriptedClock::at_epoch();
    let bus = MemoryHub::new(Arc::new(clock.clone()));
    let counted = rejection::RejectOnce::new(Arc::new(bus.connect("state")));
    let c = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    let writer = of("old");
    for (event, seq) in events.into_iter().zip(1..) {
        apply(&writer, &c, event, seq).await;
    }
    entries(&counted);
    let reads = BesideReads::new(reads).unwrap();
    let reader = Projector::configured(Shown::default(), reads);
    (clock, c, counted, writer, reader)
}

#[tokio::test]
async fn the_setting_limits_the_reads_of_the_index() {
    let events = (1..=4).map(|n| issue(100 + n)).collect();
    let (clock, c, counted, _, second) = limited(events, 2).await;
    let mut reading = Box::pin(round(&second, &c));
    assert!(futures::poll!(&mut reading).is_pending());
    assert_eq!(entries(&counted), [1]);
    for seq in 2..=4 {
        clock.advance(chrono::Duration::milliseconds(499));
        assert!(futures::poll!(&mut reading).is_pending());
        assert!(entries(&counted).is_empty());
        clock.advance(chrono::Duration::milliseconds(1));
        assert_eq!(futures::poll!(&mut reading).is_ready(), seq == 4);
        assert_eq!(entries(&counted), [seq]);
    }
}

#[tokio::test]
async fn a_late_wake_lets_one_read_go_and_not_all_that_were_due() {
    let events = (1..=4).map(|n| issue(100 + n)).collect();
    let (clock, c, counted, _, second) = limited(events, 1).await;
    let mut reading = Box::pin(round(&second, &c));
    assert!(futures::poll!(&mut reading).is_pending());
    assert_eq!(entries(&counted), [1]);
    clock.advance(chrono::Duration::seconds(3));
    assert!(futures::poll!(&mut reading).is_pending());
    assert_eq!(entries(&counted), [2]);
    // It catches up on a tenth of a second at most.
    for (seq, wait) in [(3, 900), (4, 1_000)] {
        clock.advance(chrono::Duration::milliseconds(wait - 1));
        assert!(futures::poll!(&mut reading).is_pending());
        assert!(entries(&counted).is_empty(), "{seq}");
        clock.advance(chrono::Duration::milliseconds(1));
        assert_eq!(futures::poll!(&mut reading).is_ready(), seq == 4);
        assert_eq!(entries(&counted), [seq]);
    }
}

#[tokio::test]
async fn a_round_that_is_dropped_leaves_no_turns_taken() {
    let events = (1..=4).map(|n| issue(100 + n)).collect();
    let (clock, c, counted, _, second) = limited(events, 1).await;
    let mut dropped = Box::pin(round(&second, &c));
    assert!(futures::poll!(&mut dropped).is_pending());
    drop(dropped);
    assert_eq!(entries(&counted), [1]);
    let mut reading = Box::pin(round(&second, &c));
    assert!(futures::poll!(&mut reading).is_pending());
    assert!(entries(&counted).is_empty());
    clock.advance(chrono::Duration::seconds(1));
    assert!(futures::poll!(&mut reading).is_pending());
    assert_eq!(entries(&counted), [1]);
}

#[tokio::test]
async fn short_rounds_share_one_limit() {
    let (clock, c, counted, first, second) = limited(vec![issue(101)], 1).await;
    round(&second, &c).await;
    assert_eq!(entries(&counted), [1]);
    for seq in 2..=3 {
        apply(&first, &c, issue(100 + seq), seq).await;
        entries(&counted);
        let mut reading = Box::pin(round(&second, &c));
        assert!(futures::poll!(&mut reading).is_pending());
        assert!(entries(&counted).is_empty());
        clock.advance(chrono::Duration::seconds(1));
        assert!(futures::poll!(&mut reading).is_ready());
        assert_eq!(entries(&counted), [seq]);
    }
}

#[tokio::test]
async fn the_limit_holds_for_what_a_skip_reads_again() {
    let mut skip = example("override-record.v1", "skip-done");
    skip["env"]["kind"] = json!("evt.state.override");
    skip["body"]["item"]["id"] = json!("event-1");
    let (clock, c, counted, _, second) = limited(vec![issue(101), skip], 1).await;
    let mut reading = Box::pin(round(&second, &c));
    // Both entries, the one that the skip names, and whether that was given again.
    for (n, seq) in [1, 2, 1, 1].into_iter().enumerate() {
        assert_eq!(futures::poll!(&mut reading).is_ready(), n == 3);
        assert_eq!(entries(&counted), [seq]);
        clock.advance(chrono::Duration::seconds(1));
    }
}

#[tokio::test]
async fn takeover_does_not_replay_intentionally_expired_timelines() {
    use hgl_ai_kit::Hub;
    for already_removed in [true, false] {
        let (bus, old, new, counted) = pair();
        let rules = bus.connect("rules");
        let key = "doc.state.timeline.hgl-ai.2385";
        if already_removed {
            rules
                .doc_create("doc.rules.rules", json!({}))
                .await
                .unwrap();
        }
        apply(&of("old"), &old, example("evt.forge.issue.v1", "closed"), 1).await;
        let standby = of("new");
        if !already_removed {
            // The policy changes between rounds, before the writer sees it.
            assert_eq!(round(&standby, &new).await, read(1, 1));
            rules
                .doc_create("doc.rules.rules", json!({}))
                .await
                .unwrap();
        }
        assert_eq!(
            round(&standby, &new).await,
            read(1, u64::from(already_removed))
        );
        only_pictures(&bus);
        assert_eq!(
            old.hub.doc_get(key).await.unwrap().is_none(),
            already_removed
        );
        entries(&counted);
        apply(&of("new"), &new, issue(102), 2).await;
        assert!(!entries(&counted).contains(&1));
        assert!(old.hub.doc_get(key).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn takeover_rechecks_a_dirty_timeline_after_a_second_close() {
    let Expiry { bus, c, clock, .. } = expiry().await;
    let (new, counted) = standby(&bus);
    let writer = of("old");
    let closed = example("evt.forge.issue.v1", "closed");
    let key = "doc.state.timeline.hgl-ai.2385";
    apply(&writer, &c, closed.clone(), 1).await;
    clock.advance(chrono::Duration::minutes(5));
    assert_eq!(round(&of("new"), &new).await, read(1, 1));
    apply(&writer, &c, example("evt.forge.issue.v1", "opened"), 2).await;
    apply(&writer, &c, closed, 3).await;
    clock.advance(chrono::Duration::minutes(5));
    assert!(c.hub.doc_get(key).await.unwrap().is_some());
    entries(&counted);
    apply(&of("new"), &new, issue(102), 4).await;
    assert!(!entries(&counted).contains(&1));
    assert!(c.hub.doc_get(key).await.unwrap().is_none());
}

#[tokio::test]
async fn longer_retention_counts_the_whole_standby_replay() {
    use hgl_ai_kit::Hub;
    let Expiry {
        bus,
        c,
        clock,
        rules,
        rev,
    } = expiry().await;
    let (new, counted) = standby(&bus);
    let reader = of("new");
    apply(&of("old"), &c, example("evt.forge.issue.v1", "closed"), 1).await;
    clock.advance(chrono::Duration::minutes(5));
    assert_eq!(round(&reader, &new).await, read(1, 1));
    entries(&counted);
    rules
        .doc_update("doc.rules.rules", json!({"timeline_kept":"1h"}), rev)
        .await
        .unwrap();
    let restored = round(&reader, &new).await;
    assert!(entries(&counted).contains(&1));
    assert_eq!(restored, read(1, 1));
    assert_eq!(round(&reader, &new).await, read(1, 0));
    only_pictures(&bus);
}
