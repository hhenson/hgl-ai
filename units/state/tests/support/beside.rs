//! The history read beside a running writer of another fold.
use super::*;
use chrono::Duration;
use futures::{TryStreamExt, channel::mpsc};
use hgl_ai_kit::clock::ScriptedClock;
use hgl_ai_state::{BesideReads, Round, Shown, serve};
use saved::{
    FOLDS, an_hour, entries, example_events, issue, lists, overwrite, saved_folds, timed, usable,
};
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
async fn a_save_beside_the_writer_makes_it_list_nothing() {
    let (_, old, new, _) = pair();
    let counted = rejection::RejectOnce::new(old.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    let (first, second) = (of("old"), of("new"));
    apply(&first, &held, issue(101), 1).await;
    lists(&counted);
    for seq in [2, 4] {
        round(&second, &new).await;
        for seq in [seq, seq + 1] {
            apply(&first, &held, issue(100 + seq), seq).await;
            assert_eq!(saved_folds(&old).await, ["new", "old"]);
        }
    }
    assert_eq!(lists(&counted), [""; 0]);
}

const NEW: &str = "doc.state.picture.head.new";
const ALL: &str = "doc.state.picture.folds";

/// A picture of `new`, which the writer drops with its next save: of the other folds'
/// pictures only the furthest stays. The next round has an event more. Gives the next
/// slot of `new` to be used.
async fn to_be_dropped(old: &Ctx, new: &Ctx, first: &Projector, second: &Projector) -> String {
    apply(first, old, issue(101), 1).await;
    round(second, new).await;
    let mut far = get(old, "picture.head.old").await;
    far["through"] = json!(100);
    far["sections"] = json!([]);
    let key = "doc.state.picture.head.far";
    old.hub.doc_create(key, far).await.unwrap();
    let mut folds = get(old, FOLDS).await;
    folds["slots"]["far"] = json!(0);
    let next = folds["slots"]["new"].as_u64().unwrap();
    overwrite(old, FOLDS, folds).await;
    // An entry of the index that the writer has not folded.
    let entry = json!({"message":msg(issue(104), 4).to_json(),"at":"20261231T000000Z"});
    let index = "doc.state.event.00000000000000000004";
    old.hub.doc_create(index, entry).await.unwrap();
    format!("doc.state.picture.new.{next}")
}

async fn slots_of_new(c: &Ctx) -> Vec<String> {
    c.hub.doc_keys("doc.state.picture.new.").await.unwrap()
}

// The writer removes a picture as it is saved, and its last part comes after that.
#[tokio::test]
async fn a_part_that_a_dropped_picture_got_later_is_removed() {
    // The part comes before the writer notes the removal, or after that. And the save
    // beside it ends as its head is gone, or as an epoch began.
    for (before, epoch) in [(false, false), (true, false), (true, true)] {
        let (bus, old, clock) = timed();
        let (new, counted) = standby(&bus);
        let writing = rejection::RejectOnce::new(old.hub.clone());
        let held = Ctx {
            unit: "state".into(),
            hub: writing.clone(),
        };
        let (first, second) = (of("old"), of("new"));
        let next = to_be_dropped(&old, &new, &first, &second).await;
        let write = counted.hold_write(&next);
        let removal = writing.hold_removal(NEW);
        let mut beside = Box::pin(round(&second, &new));
        tokio::select! {
            _ = &mut beside => panic!("it wrote no part"),
            () = write.reached.notified() => {}
        }
        let mut saving = Box::pin(apply(&first, &held, issue(102), 2));
        tokio::select! {
            () = &mut saving => panic!("it removed no head"),
            () = removal.reached.notified() => {}
        }
        // It has looked for the slots by then.
        let noted = writing.hold_write(ALL);
        removal.open.notify_one();
        tokio::select! {
            () = &mut saving => panic!("it noted nothing"),
            () = noted.reached.notified() => {}
        }
        if epoch {
            let mut writer = get(&old, "event.writer").await;
            writer["epoch"] = json!("another");
            overwrite(&old, "event.writer", writer).await;
        }
        write.open.notify_one();
        let found = if before {
            let found = beside.await;
            noted.open.notify_one();
            saving.await;
            found
        } else {
            noted.open.notify_one();
            saving.await;
            beside.await
        };
        assert_eq!((found.through, found.saved), (4, None));
        assert!(slots_of_new(&old).await.contains(&next));
        clock.advance(an_hour());
        apply(&first, &old, issue(103), 3).await;
        assert_eq!(slots_of_new(&old).await, [""; 0], "{before} {epoch}");
        // It was there, so it is looked for once more.
        assert!(get(&old, FOLDS).await["gone"]["new"].is_i64());
        clock.advance(an_hour());
        apply(&first, &old, issue(105), 5).await;
        assert!(get(&old, FOLDS).await["slots"]["new"].is_null());
        saved_folds(&old).await;
    }
}

// A first save with many slots to make goes on for longer than the writer looks for them.
#[tokio::test]
async fn a_long_save_of_a_dropped_picture_ends_before_it_is_forgotten() {
    let (bus, old, clock) = timed();
    let (new, counted) = standby(&bus);
    let (first, second) = (of("old"), of("new"));
    apply(&first, &old, issue(101), 1).await;
    let answer = counted.hold_answer("doc.state.picture.new.1");
    let mut beside = Box::pin(round(&second, &new));
    tokio::select! {
        _ = &mut beside => panic!("it wrote no part"),
        () = answer.reached.notified() => {}
    }
    for seq in 2..=3 {
        apply(&first, &old, issue(100 + seq), seq).await;
        assert_eq!(slots_of_new(&old).await, [""; 0]);
        clock.advance(an_hour());
    }
    assert!(get(&old, FOLDS).await["slots"]["new"].is_null());
    answer.open.notify_one();
    assert_eq!(beside.await.saved, None);
    assert_eq!(slots_of_new(&old).await, [""; 0]);
    assert_eq!(saved_folds(&old).await, ["old"]);
}

// The writer takes an hour for another fold first. A part is on its way as it then removes
// the head, and its next save comes at once.
#[tokio::test]
async fn the_hour_of_a_dropped_picture_begins_with_its_removal() {
    let (bus, old, clock) = timed();
    let (new, counted) = standby(&bus);
    let writing = rejection::RejectOnce::new(old.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: writing.clone(),
    };
    let (first, second) = (of("old"), of("new"));
    apply(&first, &old, issue(101), 1).await;
    let other = "doc.state.picture.head.another";
    let head = json!({"discarded":true});
    old.hub.doc_create(other, head).await.unwrap();
    let mut folds = get(&old, FOLDS).await;
    folds["slots"]["another"] = json!(0);
    overwrite(&old, FOLDS, folds).await;

    let answer = counted.hold_answer("doc.state.picture.new.1");
    let late = "doc.state.picture.new.2";
    let write = counted.hold_write(late);
    let mut beside = Box::pin(round(&second, &new));
    tokio::select! {
        _ = &mut beside => panic!("it wrote no part"),
        () = answer.reached.notified() => {}
    }
    let removal = writing.hold_removal(other);
    let mut saving = Box::pin(apply(&first, &held, issue(102), 2));
    tokio::select! {
        () = &mut saving => panic!("it removed no head"),
        () = removal.reached.notified() => {}
    }
    clock.advance(an_hour());
    // Its head is still there as it looks.
    answer.open.notify_one();
    tokio::select! {
        _ = &mut beside => panic!("it wrote no other part"),
        () = write.reached.notified() => {}
    }
    removal.open.notify_one();
    saving.await;
    assert!(old.hub.doc_get(NEW).await.unwrap().is_none());
    apply(&first, &old, issue(103), 3).await;
    write.open.notify_one();
    assert_eq!(beside.await.saved, None);
    assert!(slots_of_new(&old).await.contains(&late.to_owned()));
    for seq in 4..=5 {
        clock.advance(an_hour());
        apply(&first, &old, issue(100 + seq), seq).await;
        assert_eq!(slots_of_new(&old).await, [""; 0]);
    }
    assert!(get(&old, FOLDS).await["slots"]["new"].is_null());
    assert_eq!(saved_folds(&old).await, ["old"]);
}

// The whole save beside the writer comes as that one has read how many slots there are.
#[tokio::test]
async fn slots_that_a_dropped_picture_got_since_they_were_counted_are_removed() {
    let (_, old, new, _) = pair();
    let writing = rejection::RejectOnce::new(old.hub.clone());
    let held = Ctx {
        unit: "state".into(),
        hub: writing.clone(),
    };
    let (first, second) = (of("old"), of("new"));
    let next = to_be_dropped(&old, &new, &first, &second).await;
    let counting = writing.hold_read(NEW);
    tokio::join!(apply(&first, &held, issue(102), 2), async {
        counting.reached.notified().await;
        assert_eq!(round(&second, &new).await.saved, Some(4));
        assert!(slots_of_new(&old).await.contains(&next));
        counting.open.notify_one();
    });
    assert_eq!(slots_of_new(&old).await, [""; 0]);
    assert_eq!(saved_folds(&old).await, ["far", "old"]);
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

// Wait for the committed index entry, so a subsequent round includes it.
async fn deliver(bus: &MemoryHub, c: &Ctx, n: u64) -> u64 {
    let mut event = issue(n);
    event["env"]["id"] = json!(format!("pair-{n}"));
    let place = bus.inject("evt.forge.issue", serde_json::to_vec(&event).unwrap());
    let key = format!("doc.state.event.{:020}", place.seq);
    let writes = c.hub.doc_watch(&key).await.unwrap();
    let committed = writes.try_filter(|d| futures::future::ready(d.value["pending"] != true));
    futures::pin_mut!(committed);
    committed.try_next().await.unwrap().unwrap();
    place.seq
}

struct Pair {
    faults: Arc<rejection::RejectOnce>,
    bus: MemoryHub,
    clock: ScriptedClock,
    c: Ctx,
    first: mpsc::UnboundedSender<()>,
    old: tokio::task::JoinHandle<anyhow::Result<()>>,
    original: hgl_ai_kit::Revision,
    reading: hgl_ai_kit::hub::memory::Gate,
}

async fn serving(limit: impl Into<Option<Duration>> + Send + 'static, number: u64) -> Pair {
    let (bus, clock) = MemoryHub::scripted();
    bus.only("req.*.health", &["operator"]);
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let (first, stop) = mpsc::unbounded();
    let faults = rejection::RejectOnce::new(c.hub.clone());
    let old = tokio::spawn(serve(faults.clone(), of("old"), limit, stop));
    let seq = deliver(&bus, &c, number).await;
    let original = writer(&c).await;
    assert_eq!(saved::health(&bus.connect("operator")).await["level"], "ok");
    let reading = bus.gate(&format!("get:doc.state.event.{seq:020}"));
    Pair {
        faults,
        bus,
        clock,
        c,
        first,
        old,
        original,
        reading,
    }
}

/// Stop the writer beside its registered standby. Gives the request, and the tickets after it.
async fn ask_to_stop(
    c: &Ctx,
    first: &mpsc::UnboundedSender<()>,
) -> (hgl_ai_kit::Revisions, hgl_ai_kit::Doc) {
    let mut tickets = c.hub.doc_watch("doc.state.handoff").await.unwrap();
    let _registered = tickets.try_next().await.unwrap().unwrap();
    first.unbounded_send(()).unwrap();
    let asked = tickets.try_next().await.unwrap().unwrap();
    assert!(asked.value["request"].is_string());
    (tickets, asked)
}

async fn renewals(c: &Ctx, clock: &ScriptedClock, rounds: usize) {
    let mut leases = c.hub.doc_watch("doc.state.service").await.unwrap();
    let owner = leases.try_next().await.unwrap().unwrap();
    for _ in 0..rounds {
        clock.advance(chrono::Duration::minutes(1));
        let renewed = leases.try_next().await.unwrap().unwrap();
        assert_eq!(
            owner.value["_lease"]["token"],
            renewed.value["_lease"]["token"]
        );
    }
}

#[tokio::test]
async fn a_stop_waits_for_the_reader_and_only_the_successor_takes_the_tail() {
    let limit = Duration::minutes(30);
    let Pair {
        bus,
        clock,
        c,
        first,
        old,
        original,
        reading,
        ..
    } = serving(limit, 101).await;
    let operator = bus.connect("operator");
    let (second, stop) = mpsc::unbounded();
    let standby = of("new");
    let counted = rejection::RejectOnce::new(Arc::new(bus.connect("state")));
    let new = tokio::spawn(serve(counted.clone(), standby.clone(), limit, stop));
    reading.reached().await;
    assert_eq!(
        bus.stored()
            .iter()
            .filter(|s| s.subject == "evt.state.up")
            .count(),
        2
    );
    let check = standby.checks(&c).await;
    let far = "standby: reading, 0 of ";
    assert!(check[0].detail.starts_with(far), "{}", check[0].detail);
    assert_eq!(check[0].level, hgl_ai_kit::Level::Ok);
    let (mut tickets, asked) = ask_to_stop(&c, &first).await;
    // A full lease passes while the reader is behind. The same owner
    // renews throughout the wait.
    renewals(&c, &clock, 2).await;
    assert_eq!(saved::health(&operator).await["level"], "ok");
    let more = deliver(&bus, &c, 102).await;
    assert_eq!(writer(&c).await, original);
    // It saves meanwhile, so a way back reads only what came since.
    let mut saves = c.hub.doc_watch("doc.state.picture.head.old").await.unwrap();
    while saves.try_next().await.unwrap().unwrap().value["through"] != more {}

    let drain = bus.gate("create:doc.state.task.demo.105");
    let mut held = issue(105);
    held["env"]["id"] = json!("pair-drain");
    let pending = bus.inject("evt.forge.issue", serde_json::to_vec(&held).unwrap());
    drain.reached().await;
    let claim = bus.gate("put:doc.state.event.writer");
    reading.open();
    let ready = tickets.try_next().await.unwrap().unwrap();
    assert_eq!(ready.value["ready"], asked.value["request"]);
    let accepted = tickets.try_next().await.unwrap().unwrap();
    assert_eq!(accepted.value["accepted"], true);
    let withdrawing = bus.gate("get:doc.state.handoff");
    second.unbounded_send(()).unwrap();
    withdrawing.reached().await;
    withdrawing.open();
    assert_eq!(standby.checks(&c).await[0].detail, "standby: reading");
    drain.open();
    claim.reached().await;
    old.await.unwrap().unwrap();
    assert_eq!(get(&c, "picture.head.new").await["through"], more);
    assert_eq!(saved::health(&operator).await["detail"], "standby: reading");
    // The writer indexes both up events as well.
    assert_eq!(entries(&counted), (1..=pending.seq).collect::<Vec<_>>());
    // Already published when the new consumer opens.
    let mut tail = issue(103);
    tail["env"]["id"] = json!("pair-tail");
    let place = bus.inject("evt.forge.issue", serde_json::to_vec(&tail).unwrap());
    claim.open();
    deliver(&bus, &c, 104).await;
    assert_ne!(
        get(&c, &format!("event.{:020}", place.seq)).await["pending"],
        true
    );
    assert_eq!(
        get(&c, "task.demo.105").await["folded"]["place"],
        pending.seq
    );
    let later = entries(&counted);
    assert!(later.iter().all(|&place| place > more), "{later:?}");
    assert_ne!(writer(&c).await, original);
    assert_eq!(get(&c, "event.writer").await["fold"], "new");
    assert!(usable(&c, "old").await);
    assert_eq!(saved::health(&operator).await["level"], "ok");
    second.unbounded_send(()).unwrap();
    new.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_failed_listener_withdraws_before_the_writer_can_accept() {
    let limit = Duration::minutes(1);
    let Pair {
        bus,
        c,
        first,
        old,
        reading,
        original,
        ..
    } = serving(limit, 110).await;
    let client = rejection::RejectOnce::new(Arc::new(bus.connect("state")));
    let fail = client.fail_requests();
    let standby = tokio::spawn(serve(client, of("new"), limit, futures::stream::pending()));
    reading.reached().await;
    let _asked = ask_to_stop(&c, &first).await;
    let ready = bus.gate("put:doc.state.handoff");
    reading.open();
    ready.reached().await;
    let accept = bus.gate("put:doc.state.handoff");
    ready.open();
    accept.reached().await;
    fail.send(()).unwrap();
    assert!(standby.await.unwrap().is_err());
    let ticket = get(&c, "handoff").await;
    assert_eq!(ticket["ready"], ticket["request"]);
    assert_eq!(ticket["withdrawn"], true);
    accept.open();
    deliver(&bus, &c, 111).await;
    assert_eq!(writer(&c).await, original);
    drop(first);
    old.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_lost_acceptance_reply_and_listener_failures_do_not_break_transfer() {
    let limit = Duration::minutes(1);
    let Pair {
        bus,
        clock,
        c,
        first,
        old,
        reading,
        faults,
        ..
    } = serving(limit, 120).await;
    let client = rejection::RejectOnce::new(Arc::new(bus.connect("state")));
    let fail = client.fail_requests();
    let (stop, stops) = mpsc::unbounded();
    let mut standby = tokio::spawn(serve(client.clone(), of("new"), limit, stops));
    reading.reached().await;
    let release = bus.gate("put:doc.state.service");
    let handoff = "doc.state.handoff";
    let _asked = ask_to_stop(&c, &first).await;
    // With the standby still reading, the writer's next update accepts its reply.
    faults.take_reads();
    faults.lose_answer(handoff);
    reading.open();
    release.reached().await;
    assert!(faults.take_reads().iter().any(|name| name == handoff));
    let accepted = get(&c, "handoff").await;
    assert_eq!(accepted["accepted"], true);
    let fail_acquire = client.fail_requests();
    fail.send(()).unwrap();
    standby_up(&bus, 3).await;
    stop.unbounded_send(()).unwrap();
    assert_eq!(get(&c, "handoff").await, accepted);
    let claim = bus.gate("put:doc.state.event.writer");
    let acquire = bus.gate("put:doc.state.service");
    release.open();
    old.await.unwrap().unwrap();
    acquire.reached().await;
    let fail_claim = client.fail_requests();
    fail_acquire.send(()).unwrap();
    standby_up(&bus, 4).await;
    stop.unbounded_send(()).unwrap();
    acquire.open();
    claim.reached().await;
    fail_claim.send(()).unwrap();
    standby_up(&bus, 5).await;
    renewals(&c, &clock, 1).await;
    stop.unbounded_send(()).unwrap();
    claim.open();
    tokio::select! {
        ended = &mut standby => panic!("standby stop retired the new writer: {ended:?}"),
        _ = deliver(&bus, &c, 121) => {}
    }
    assert_eq!(saved::health(&bus.connect("operator")).await["level"], "ok");
    assert_eq!(get(&c, "event.writer").await["fold"], "new");
    stop.unbounded_send(()).unwrap();
    standby.await.unwrap().unwrap();
}

async fn standby_up(bus: &MemoryHub, count: usize) {
    bus.until(|hub| {
        hub.stored()
            .iter()
            .filter(|s| s.subject == "evt.state.up")
            .count()
            == count
    })
    .await;
    let check = saved::health(&bus.connect("operator")).await;
    let detail = check["detail"].as_str().unwrap();
    assert!(detail.starts_with("standby: reading"), "{detail}");
}

#[tokio::test]
async fn a_dead_standby_cannot_retire_the_writer_even_after_the_limit() {
    let limit = Duration::seconds(10);
    let Pair {
        bus,
        clock,
        c,
        first,
        old,
        original,
        reading,
        ..
    } = serving(limit, 201).await;
    let (second, stop) = mpsc::unbounded();
    let new = tokio::spawn(serve(
        Arc::new(bus.connect("state")),
        of("dead"),
        limit,
        stop,
    ));
    reading.reached().await;
    second.unbounded_send(()).unwrap();
    new.await.unwrap().unwrap();
    let (mut tickets, asked) = ask_to_stop(&c, &first).await;
    clock.advance(limit);
    // Even a reply arriving at the deadline cannot retire the writer.
    let mut late = asked.value.clone();
    late["withdrawn"] = json!(false);
    late["ready"] = late["request"].clone();
    c.hub
        .doc_update("doc.state.handoff", late, asked.revision)
        .await
        .unwrap();
    let _late = tickets.try_next().await.unwrap().unwrap();
    // A second challenge proves the first wait ended and its answer expired.
    first.unbounded_send(()).unwrap();
    let again = tickets.try_next().await.unwrap().unwrap();
    assert_ne!(asked.value["request"], again.value["request"]);
    clock.advance(limit);
    deliver(&bus, &c, 202).await;
    assert_eq!(writer(&c).await, original);
    assert_eq!(saved::health(&bus.connect("operator")).await["level"], "ok");
    drop(first);
    old.await.unwrap().unwrap();
}

async fn health_checks(hub: &dyn hgl_ai_kit::Hub) -> Vec<Value> {
    let until = hub.clock().now() + Duration::minutes(1);
    let ask = hgl_ai_kit::Draft::new("req.state.health", json!({}));
    let hgl_ai_kit::Answer::Reply(reply) = hub.request(ask, until).await.unwrap() else {
        panic!("no health report")
    };
    reply.body["value"]["checks"].as_array().unwrap().clone()
}

#[tokio::test]
async fn writer_health_reports_failed_handoff_until_a_later_handoff_is_accepted() {
    let limit = Duration::seconds(10);
    let (bus, clock) = MemoryHub::scripted();
    bus.only("req.*.health", &["operator"]);
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let operator = bus.connect("operator");
    let (first, stop) = mpsc::unbounded();
    let old_fold = of("old");
    let old = tokio::spawn(serve(c.hub.clone(), old_fold.clone(), limit, stop));
    let seq = deliver(&bus, &c, 250).await;
    let original = writer(&c).await;

    // Before the first handoff, writer health has no handoff check.
    assert!(
        health_checks(&operator)
            .await
            .iter()
            .all(|check| check["name"] != "handoff")
    );

    let reading = bus.gate(&format!("get:doc.state.event.{seq:020}"));
    let counted = rejection::RejectOnce::new(Arc::new(bus.connect("state")));
    let new_fold = of("new");
    let (second, second_stops) = mpsc::unbounded();
    let new = tokio::spawn(serve(
        counted.clone(),
        new_fold.clone(),
        limit,
        second_stops,
    ));
    reading.reached().await;

    // Still none while the standby reads before any handoff has failed.
    counted.take_requests(false);
    assert!(
        health_checks(&operator)
            .await
            .iter()
            .all(|check| check["name"] != "handoff")
    );
    counted.take_requests(true);

    // First handoff times out with the same standby still blocked.
    let (mut tickets, asked) = ask_to_stop(&c, &first).await;
    // Two lease renewals cross the 10s deadline and ensure `own` finished the
    // failed handoff arm and returned to waiting for the next stop.
    renewals(&c, &clock, 2).await;
    assert_eq!(writer(&c).await, original);

    counted.take_requests(false);
    let checks = health_checks(&operator).await;
    counted.take_requests(true);
    let check = checks
        .iter()
        .find(|check| check["name"] == "handoff")
        .expect("writer reports failed handoff");
    assert_eq!(check["level"], "warn");
    assert_eq!(check["detail"], "standby did not catch up in time");
    assert!(!check["detail"].as_str().unwrap().starts_with("standby: "));
    assert!(
        new_fold
            .checks(&c)
            .await
            .iter()
            .all(|check| check.name != "handoff")
    );

    // The warning stays while a retry is in flight.
    first.unbounded_send(()).unwrap();
    let retry = tickets.try_next().await.unwrap().unwrap();
    assert_ne!(retry.value["request"], asked.value["request"]);
    counted.take_requests(false);
    let checks = health_checks(&operator).await;
    counted.take_requests(true);
    let check = checks
        .iter()
        .find(|check| check["name"] == "handoff")
        .expect("warning persists across retry");
    assert_eq!(check["level"], "warn");
    assert_eq!(check["detail"], "standby did not catch up in time");

    // A later failure replaces the detail with the latest reason.
    overwrite(
        &c,
        "handoff",
        json!({"owner": retry.value["owner"], "next": retry.value["next"]}),
    )
    .await;
    let _replaced = tickets.try_next().await.unwrap().unwrap();
    first.unbounded_send(()).unwrap();
    let third = tickets.try_next().await.unwrap().unwrap();
    assert!(third.value["request"].is_string());
    counted.take_requests(false);
    let checks = health_checks(&operator).await;
    counted.take_requests(true);
    let check = checks
        .iter()
        .find(|check| check["name"] == "handoff")
        .expect("warning updates to latest reason");
    assert_eq!(check["level"], "warn");
    assert_eq!(check["detail"], "standby changed");

    // Acceptance of a later handoff clears the warning on the writer.
    reading.open();
    let ready = tickets.try_next().await.unwrap().unwrap();
    assert_eq!(ready.value["ready"], third.value["request"]);
    let accepted = tickets.try_next().await.unwrap().unwrap();
    assert_eq!(accepted.value["accepted"], true);
    old.await.unwrap().unwrap();
    assert!(
        old_fold
            .checks(&c)
            .await
            .iter()
            .all(|check| check.name != "handoff")
    );

    deliver(&bus, &c, 251).await;
    assert_eq!(get(&c, "event.writer").await["fold"], "new");
    assert!(
        health_checks(&operator)
            .await
            .iter()
            .all(|check| check["name"] != "handoff")
    );
    second.unbounded_send(()).unwrap();
    new.await.unwrap().unwrap();
}

#[tokio::test]
async fn takeover_publishes_an_unrelated_change_after_a_late_link() {
    let (_, c) = context();
    let old = of("old");
    let new = of("new");
    apply(&old, &c, issue(301), 1).await;
    let key = "task.demo.301";
    let expected = get(&c, key).await;
    let mut different = expected.clone();
    different["priority"] = json!("old fold");
    overwrite(&c, key, different.clone()).await;
    let mut review = example("evt.forge.review.v1", "changes-with-text");
    let mut link = example("evt.forge.pr.v1", "opened");
    for event in [&mut review, &mut link] {
        event["env"]["about"] = json!({"repo":"demo","pr":18,"head":"a".repeat(40)});
    }
    link["env"]["about"]["issue"] = json!(302);
    apply(&old, &c, review, 2).await;
    assert_eq!(round(&new, &c).await, read(2, 2));
    apply(&old, &c, link, 3).await;
    assert_eq!(round(&new, &c).await, read(3, 1));
    assert_eq!(get(&c, key).await, different);
    let running = hgl_ai_state::start_with(c.hub.clone(), new).await.unwrap();
    assert_eq!(get(&c, key).await, expected);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn the_tail_is_measured_after_the_read() {
    let (bus, clock) = MemoryHub::scripted();
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    let limit = Duration::minutes(1);
    let lease = hgl_ai_kit::lock_acquire(c.hub.clone(), "doc.state.service", "writer", limit)
        .await
        .unwrap();
    let old = of("old");
    apply(&old, &c, issue(401), 1).await;
    let counted = rejection::RejectOnce::new(Arc::new(bus.connect("state")));
    // Catch-up must use the same rules snapshot as the paced round.
    use hgl_ai_kit::Hub;
    bus.connect("rules")
        .doc_create(
            "doc.rules.rules",
            json!({"state":{"beside_reads_per_second":1}}),
        )
        .await
        .unwrap();
    let new = Projector::configured(Shown::default(), BesideReads::default());
    let (stop, stops) = mpsc::unbounded();
    let mut standby = Box::pin(serve(counted.clone(), new, limit, stops));
    assert!(futures::poll!(&mut standby).is_pending());
    assert_eq!(entries(&counted), [1]);
    apply(&old, &c, issue(402), 2).await;
    let mut ticket = get(&c, "handoff").await;
    ticket["request"] = json!("catch-up");
    overwrite(&c, "handoff", ticket).await;
    let held = bus.gate("get:doc.state.event.00000000000000000002");
    clock.advance(Duration::seconds(1));
    assert!(futures::poll!(&mut standby).is_pending());
    held.reached().await;
    apply(&old, &c, issue(403), 3).await;
    apply(&old, &c, issue(404), 4).await;
    // The folded prefix ends inside the part. Place 2 is also in the index.
    let rows =
        crate::past::move_in(c.hub.as_ref(), &[], std::slice::from_ref(&(1..=3)), &[2]).await;
    let part = rows[0].key();
    assert_eq!(entries(&counted), [2]);
    held.open();
    assert!(futures::poll!(&mut standby).is_pending());
    assert!(!counted.take_reads().contains(&part));
    clock.advance(Duration::seconds(1));
    assert!(futures::poll!(&mut standby).is_pending());
    assert!(counted.take_reads().contains(&part));
    assert!(get(&c, "handoff").await["ready"].is_null());
    for _ in 0..2 {
        clock.advance(Duration::seconds(1));
        assert!(futures::poll!(&mut standby).is_pending());
    }
    assert_eq!(entries(&counted), [4]);
    assert_eq!(get(&c, "handoff").await["ready"], "catch-up");
    stop.unbounded_send(()).unwrap();
    standby.await.unwrap();
    assert_eq!(get(&c, "handoff").await["withdrawn"], true);
    lease.release().await.unwrap();
}

#[tokio::test]
async fn the_listener_renews_and_cannot_activate_after_expiry() {
    let (bus, clock) = MemoryHub::scripted();
    let client = rejection::RejectOnce::new(Arc::new(bus.connect("state")));
    let held = client.hold_consumer("state");
    let mut owner = Box::pin(serve(
        client.clone(),
        of("old"),
        Duration::minutes(3),
        futures::stream::pending(),
    ));
    assert!(futures::poll!(&mut owner).is_pending());
    held.reached.notified().await;
    let before = hgl_ai_kit::lock_get(client.as_ref(), "doc.state.service")
        .await
        .unwrap()
        .unwrap();
    clock.advance(Duration::minutes(1));
    assert!(futures::poll!(&mut owner).is_pending());
    let after = hgl_ai_kit::lock_get(client.as_ref(), "doc.state.service")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(before.token, after.token);
    assert_eq!(after.until, before.until + Duration::minutes(1));
    clock.advance(Duration::minutes(2));
    let replacement = hgl_ai_kit::lock_acquire(
        client.clone(),
        "doc.state.service",
        "new",
        Duration::minutes(2),
    )
    .await
    .unwrap();
    held.open.notify_one();
    assert!(owner.await.is_err());
    assert!(!client.take_reads().contains(&"consume:state".to_owned()));
    assert!(bus.stored().is_empty());
    assert!(
        !bus.writes()
            .iter()
            .any(|w| w.name == "doc.state.event.writer")
    );
    replacement.release().await.unwrap();
}

#[tokio::test]
async fn a_cold_stop_cancels_replay_before_up() {
    let (bus, c) = context();
    apply(&of("old"), &c, issue(501), 1).await;
    let held = bus.gate("get:doc.state.event.00000000000000000001");
    let (stop, stops) = mpsc::unbounded();
    let owner = tokio::spawn(serve(c.hub.clone(), of("new"), Duration::minutes(1), stops));
    held.reached().await;
    stop.unbounded_send(()).unwrap();
    owner.await.unwrap().unwrap();
    assert!(bus.stored().iter().all(|s| s.subject != "evt.state.up"));
    assert!(
        hgl_ai_kit::lock_get(c.hub.as_ref(), "doc.state.service")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn lease_loss_during_drain_returns_a_blocked_delivery() {
    use futures::StreamExt;
    use hgl_ai_kit::Hub;
    let (bus, clock) = MemoryHub::scripted();
    let client = Arc::new(bus.connect("state"));
    let weak = Arc::downgrade(&client);
    let (stop, stops) = mpsc::unbounded();
    let mut owner = Box::pin(serve(client, of("old"), Duration::minutes(1), stops));
    assert!(futures::poll!(&mut owner).is_pending());
    let held = bus.gate("create:doc.state.task.demo.601");
    let place = bus.inject("evt.forge.issue", serde_json::to_vec(&issue(601)).unwrap());
    held.reached().await;
    clock.advance(Duration::seconds(59));
    stop.unbounded_send(()).unwrap();
    assert!(futures::poll!(&mut owner).is_pending());
    // Renewal is due first, independent of the host's drain setting.
    bus.cut("doc.state.service", 0);
    clock.advance(Duration::seconds(1));
    assert!(owner.await.is_err());
    assert!(
        weak.upgrade().is_none(),
        "runner still holds its connection"
    );
    held.open();
    let mut events = bus
        .connect("state")
        .consume("state", &["evt.forge.issue".into()])
        .await
        .unwrap();
    let again = events.next().await.unwrap().unwrap();
    assert_eq!(again.place(), &place);
}

#[tokio::test]
async fn a_warm_claim_publishes_the_standbys_host_version() {
    let (_bus, c) = context();
    apply(&of("old"), &c, example("evt.bridge.host.v1", "host"), 1).await;
    let before = get(&c, "host.host-a").await;
    let standby = Projector::stating_hosts(HostVersion::V2);
    round(&standby, &c).await;
    assert_eq!(get(&c, "host.host-a").await, before);
    let running = hgl_ai_state::start_with(c.hub.clone(), standby)
        .await
        .unwrap();
    let after = get(&c, "host.host-a").await;
    assert_eq!(
        after["trees"],
        example("doc.state.host.v2", "from-bridge-host")["trees"]
    );
    assert_ne!(after["trees"], before["trees"]);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_warm_claim_removes_the_timeline_that_expired_beside_the_writer() {
    use hgl_ai_kit::Hub;
    let (bus, c) = context();
    let key = "doc.state.timeline.hgl-ai.2385";
    apply(&of("old"), &c, example("evt.forge.issue.v1", "closed"), 1).await;
    bus.connect("rules")
        .doc_create("doc.rules.rules", json!({}))
        .await
        .unwrap();
    let standby = of("new");
    assert_eq!(round(&standby, &c).await, read(1, 1));
    assert!(c.hub.doc_get(key).await.unwrap().is_some());
    let running = hgl_ai_state::start_with(c.hub.clone(), standby)
        .await
        .unwrap();
    assert!(c.hub.doc_get(key).await.unwrap().is_none());
    running.stop().await.unwrap();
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

#[tokio::test]
async fn without_a_limit_only_a_standby_that_stands_still_is_given_up() {
    const PROGRESS: &str = "doc.state.handoff.progress";
    let Pair {
        faults,
        bus,
        clock,
        c,
        first,
        old,
        original,
        reading,
    } = serving(None, 801).await;
    // What another standby told before.
    let progress = json!({"whole":true,"size":1,"phase":9,"done":9,"steps":{"more":[9]}});
    let other = json!({"next":"another","request":"another","progress":progress});
    c.hub.doc_create(PROGRESS, other.clone()).await.unwrap();
    let lost = faults.fail_watch(PROGRESS);
    let client = Arc::new(bus.connect("state"));
    let new = tokio::spawn(serve(client, of("new"), None, futures::stream::pending()));
    reading.reached().await;
    let (mut tickets, asked) = ask_to_stop(&c, &first).await;
    // It tells once where it stands, and the two hours begin with that.
    renewals(&c, &clock, 1).await;
    let told = get(&c, "handoff.progress").await;
    assert_eq!(told["next"], asked.value["next"]);
    assert_eq!(told["request"], asked.value["request"]);
    assert_eq!(told["progress"]["whole"], true);
    renewals(&c, &clock, 58).await;
    // None of this is progress: another's word, a round that began again, and the last word
    // once more as the watch is opened again.
    let size = told["progress"]["size"].as_u64().unwrap();
    let mut again = told.clone();
    again["progress"]["size"] = json!(size + 1);
    for word in [other, again, told] {
        overwrite(&c, "handoff.progress", word).await;
    }
    lost.send(()).unwrap();
    // So the wait ends two hours after the first word, at minute 121.
    renewals(&c, &clock, 61).await;
    first.unbounded_send(()).unwrap();
    deliver(&bus, &c, 802).await;
    assert_eq!(get(&c, "handoff").await, asked.value);
    // The second stop is taken up once the first wait has ended, and the writer serves on.
    renewals(&c, &clock, 1).await;
    let again = tokio::select! {
        biased;
        again = tickets.try_next() => again.unwrap().unwrap(),
        () = renewals(&c, &clock, 5) => panic!("what is no progress extended the wait"),
    };
    assert_ne!(again.value["request"], asked.value["request"]);
    deliver(&bus, &c, 803).await;
    assert_eq!(writer(&c).await, original);
    // In the second wait a whole read had ended both steps, and begins again on a history that
    // has grown. It is at work in each for two hours and a half, and each minute counts, also
    // in the step that counts parts and never comes near the number of events.
    first.unbounded_send(()).unwrap();
    renewals(&c, &clock, 1).await;
    let mut word = get(&c, "handoff.progress").await;
    assert_eq!(word["request"], again.value["request"]);
    word["progress"]["size"] = json!(1_000_000);
    word["progress"]["steps"] = json!({"events read":[1_000_000],"parts":[20],"saved":[3]});
    overwrite(&c, "handoff.progress", word.clone()).await;
    word["progress"]["size"] = json!(1_010_000);
    for minute in 1..=300 {
        let (events, parts) = (minute.min(150) * 60, (minute - 150).max(0));
        let steps = json!({"events read":[1_000_000 + events],"parts":[20 + parts]});
        word["progress"]["steps"] = steps;
        overwrite(&c, "handoff.progress", word.clone()).await;
        renewals(&c, &clock, 1).await;
    }
    // Had the wait ended, the third stop would have asked anew.
    deliver(&bus, &c, 805).await;
    assert_eq!(get(&c, "handoff").await, again.value);
    reading.open();
    old.await.unwrap().unwrap();
    deliver(&bus, &c, 804).await;
    assert_eq!(get(&c, "event.writer").await["fold"], "new");
    new.abort();
}

/// `of`, where each turn that it gets takes `turn` of the scripted time. It always waits for
/// some time itself, and so the time goes on whatever the others do.
fn passing<T>(
    clock: ScriptedClock,
    turn: Duration,
    of: impl Future<Output = T>,
) -> impl Future<Output = T> {
    let mut of = Box::pin(of);
    std::future::poll_fn(move |cx| {
        clock.advance(turn);
        of.as_mut().poll(cx)
    })
}

/// A writer that has folded `history` events, and the log of a standby's connection, which
/// has each answer of both.
struct Long {
    bus: MemoryHub,
    clock: ScriptedClock,
    c: Ctx,
    first: mpsc::UnboundedSender<()>,
    old: tokio::task::JoinHandle<anyhow::Result<()>>,
    counted: Arc<rejection::RejectOnce>,
    /// The standby's.
    fold: Projector,
    log: rejection::Log,
}

async fn long(history: u64) -> Long {
    let (bus, clock) = MemoryHub::scripted();
    bus.only("req.*.health", &["operator"]);
    let c = Ctx {
        unit: "state".into(),
        hub: Arc::new(bus.connect("state")),
    };
    for seq in 1..=history {
        // EVT gave these places, and no longer has the events.
        bus.remove(&bus.inject("evt.test.filler", Vec::new()));
        let message = msg(issue(1 + seq % 2_000), seq).to_json();
        let entry = json!({"message":message,"at":"20261217T000000Z"});
        let key = format!("doc.state.event.{seq:020}");
        c.hub.doc_create(&key, entry).await.unwrap();
    }
    let counted = rejection::RejectOnce::new(Arc::new(bus.connect("state")));
    let log = counted.log();
    let next = paced();
    counted.tell_answers("new", log.clone(), next.clone());
    let served = rejection::RejectOnce::new(c.hub.clone());
    served.tell_answers("old", log.clone(), next.clone());
    let (first, stop) = mpsc::unbounded();
    let fold = Projector::saving_as("old", 1_000);
    let old = tokio::spawn(serve(served, fold, None, stop));
    deliver(&bus, &c, 1).await;
    Long {
        bus,
        clock,
        c,
        first,
        old,
        counted,
        fold: next,
        log,
    }
}

fn paced() -> Projector {
    Projector::configured(Shown::default(), BesideReads::default())
}

#[tokio::test]
async fn the_writer_waits_past_two_hours_for_a_slow_read_that_new_rules_speed_up() {
    use hgl_ai_kit::{Clock, Hub};
    let Long {
        bus,
        clock,
        c,
        first,
        old,
        counted,
        fold,
        ..
    } = long(12_000).await;
    let rules = bus.connect("rules");
    let name = "doc.rules.rules";
    // The idle writer still has the rules from before, as only its events make it read them.
    let slow = json!({"state":{"beside_reads_per_second":1}});
    let slow = rules.doc_create(name, slow).await.unwrap();
    let began = clock.now();
    let standby = serve(
        counted.clone(),
        fold.clone(),
        None,
        futures::stream::pending(),
    );
    let new = tokio::spawn(passing(clock.clone(), Duration::milliseconds(500), standby));
    let _asked = ask_to_stop(&c, &first).await;
    clock.until(began + Duration::minutes(130)).await;
    let read = entries(&counted).len();
    assert!((7_000..=7_810).contains(&read), "{read}");
    assert!(!old.is_finished());
    // Its health has the rule in force and the rate that comes of it.
    let told = fold.checks(&c).await[0].detail.clone();
    assert!(told.ends_with("; beside_reads_per_second is 1"), "{told}");
    assert!(
        told.contains(", 1.0 a second") || told.contains(", 0.9 a second"),
        "{told}"
    );
    // The same round takes the new pace.
    let fast = json!({"state":{"beside_reads_per_second":10_000}});
    rules.doc_update(name, fast, slow).await.unwrap();
    old.await.unwrap().unwrap();
    let took = clock.now() - began;
    assert!(took < Duration::minutes(160), "{took}");
    deliver(&bus, &c, 2).await;
    assert_ne!(get(&c, "event.writer").await["fold"], "old");
    new.abort();
}

#[tokio::test]
async fn a_new_fold_of_a_long_history_leaves_at_most_one_round_to_the_takeover() {
    use hgl_ai_kit::Clock;
    const HISTORY: u64 = 100_000;
    let Long {
        bus,
        clock,
        c,
        first,
        old,
        counted,
        fold,
        log,
    } = long(HISTORY).await;
    let began = clock.now();
    log.lock().unwrap().clear();
    let standby = serve(counted.clone(), fold, None, futures::stream::pending());
    let new = tokio::spawn(passing(clock.clone(), Duration::milliseconds(5), standby));
    // An event and a question come with each second, whatever the two do.
    let (feed, time, arrived) = (bus.clone(), clock.clone(), log.clone());
    let events = tokio::spawn(async move {
        let mut n = 0;
        loop {
            n += 1;
            time.until(began + Duration::seconds(n)).await;
            let mut event = issue(1_000 + n as u64 % 50);
            event["env"]["id"] = json!(format!("second-{n}"));
            feed.inject("evt.forge.issue", serde_json::to_vec(&event).unwrap());
            arrived.lock().unwrap().push("arrival".into());
        }
    });
    let (operator, time) = (bus.connect("operator"), clock.clone());
    let questions = tokio::spawn(async move {
        let mut n = 0;
        loop {
            n += 1;
            time.until(began + Duration::seconds(n)).await;
            saved::health(&operator).await;
        }
    });
    let _asked = ask_to_stop(&c, &first).await;
    // The standby has caught up, and the old one still takes an event and answers before it
    // accepts that.
    let ready = bus.gate("put:doc.state.handoff");
    ready.reached().await;
    let accept = bus.gate("put:doc.state.handoff");
    ready.open();
    accept.reached().await;
    log.lock().unwrap().push("ready".into());
    deliver(&bus, &c, 3).await;
    // Only the old one takes this question.
    counted.take_requests(false);
    let told = saved::health(&bus.connect("operator")).await;
    assert!(
        told["detail"].as_str().unwrap().starts_with("history read"),
        "{told}"
    );
    counted.take_requests(true);
    accept.open();
    old.await.unwrap().unwrap();
    // Once an event after the change is in, the new one has answered as the writer too.
    deliver(&bus, &c, 2).await;
    saved::health(&bus.connect("operator")).await;
    let took = (clock.now() - began).num_seconds() as usize;
    events.abort();
    questions.abort();
    new.abort();

    let log = std::mem::take(&mut *log.lock().unwrap());
    let arrivals = |log: &[String]| log.iter().filter(|l| *l == "arrival").count();
    let places = |log: &[String]| -> Vec<u64> {
        let keys = log
            .iter()
            .filter_map(|l| l.strip_prefix("doc.state.event."));
        keys.filter_map(|place| place.parse().ok()).collect()
    };
    assert!(
        arrivals(&log).abs_diff(took) <= 1,
        "{} in {took} s",
        arrivals(&log)
    );
    let head = format!("doc.state.{HEAD}");
    let writes = bus.writes().into_iter().filter(|w| w.name == head);
    let through = writes.filter_map(|w| w.value["through"].as_u64()).next();
    let through = through.expect("a picture saved after the first round");
    let round = log.iter().position(|l| *l == "new: saved").unwrap();
    let in_round = arrivals(&log[..round]);
    assert_eq!(places(&log[..round]), (1..=through).collect::<Vec<_>>());
    assert!(in_round >= HISTORY as usize / 1_000, "{in_round}");

    let last = log.iter().rposition(|l| l.starts_with("old: history read"));
    let last = last.expect("an answer of the old one as the writer");
    let next = log.iter().position(|l| l.starts_with("new: history read"));
    let next = next.expect("an answer of the new one as the writer");
    let ready = log.iter().position(|l| *l == "ready").unwrap();
    assert!(ready < last && last < next, "{ready} {last} {next}");
    // Each answer comes after the count of what the new one has folded by then.
    let folds = |answer: usize| -> usize {
        let count = log[answer - 1].strip_prefix("folds ");
        count.and_then(|n| n.parse().ok()).unwrap()
    };
    assert!(folds(last) >= HISTORY as usize, "{}", folds(last));
    let between = folds(next) - folds(last);
    assert!((1..=in_round).contains(&between), "{between} of {in_round}");
}

#[tokio::test]
async fn a_slow_restore_of_a_saved_picture_keeps_the_handoff_alive_past_two_hours() {
    let Pair {
        bus,
        clock,
        c,
        first,
        old,
        reading,
        ..
    } = serving(None, 901).await;
    reading.open();
    // Save a picture for fold `new` beforehand so the standby starts by restoring it.
    round(&of("new"), &c).await;
    let head = get(&c, "picture.head.new").await;
    let mut slots: Vec<_> = head["digests"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    slots.sort();
    assert!(slots.len() >= 4, "{slots:?}");
    let gates: Vec<_> = slots
        .iter()
        .map(|slot| bus.gate(&format!("get:doc.state.picture.{slot}")))
        .collect();

    let new = tokio::spawn(serve(
        Arc::new(bus.connect("state")),
        of("new"),
        None,
        futures::stream::pending(),
    ));
    for gate in &gates {
        gate.reached().await;
    }
    let (_tickets, asked) = ask_to_stop(&c, &first).await;
    // Minute 1: restore has begun with 0 parts read yet.
    renewals(&c, &clock, 1).await;
    let word = get(&c, "handoff.progress").await;
    assert_eq!(word["request"], asked.value["request"]);
    assert_eq!(word["progress"]["whole"], true);
    assert_eq!(
        word["progress"]["steps"]["parts of the saved picture read"],
        json!([0])
    );

    // Advance past two hours (131 minutes) while slowly reading one part at a time.
    let mut gates = gates.into_iter();
    for (read, minutes) in [(1, 50), (2, 50), (3, 30)] {
        gates.next().unwrap().open();
        renewals(&c, &clock, minutes).await;
        let word = get(&c, "handoff.progress").await;
        assert_eq!(
            word["progress"]["steps"]["parts of the saved picture read"],
            json!([read])
        );
    }
    // Events arriving during the restore must not block the follow-up round.
    deliver(&bus, &c, 902).await;
    deliver(&bus, &c, 903).await;
    assert_eq!(get(&c, "handoff").await, asked.value);

    // Finish the restore; the original handoff request must still succeed without another stop.
    for gate in gates {
        gate.open();
    }
    old.await.unwrap().unwrap();
    let accepted = get(&c, "handoff").await;
    assert_eq!(accepted["request"], asked.value["request"]);
    assert_eq!(accepted["accepted"], true);
    deliver(&bus, &c, 904).await;
    assert_eq!(get(&c, "event.writer").await["fold"], "new");
    new.abort();
}

#[tokio::test]
async fn equal_sized_rounds_do_not_extend_the_handoff_past_two_hours() {
    use hgl_ai_kit::Hub;
    let Pair {
        bus,
        clock,
        c,
        first,
        old,
        original,
        reading,
        ..
    } = serving(None, 920).await;
    reading.open();
    let new = tokio::spawn(serve(
        Arc::new(bus.connect("state")),
        of("new"),
        None,
        futures::stream::pending(),
    ));
    // Wait for the standby's initial round to finish and save its picture.
    let mut saved = c.hub.doc_watch("doc.state.picture.head.new").await.unwrap();
    while saved.try_next().await.unwrap().unwrap().value["through"].is_null() {}
    let through = get(&c, "picture.head.new").await["through"]
        .as_u64()
        .unwrap();
    // Keep the takeover threshold at 1 event so rounds of 3 events never catch up.
    bus.connect("rules")
        .doc_create(
            "doc.rules.rules",
            json!({"state":{"beside_reads_per_second":1}}),
        )
        .await
        .unwrap();

    // Queue exactly 3 events after `through` for round 1 (including the standby's `up`
    // if the writer committed it after the initial round), and pause before the 2nd event.
    deliver(&bus, &c, 921).await;
    let mut next_issue = 922;
    let seqs = loop {
        let mut seqs: Vec<u64> = c
            .hub
            .doc_keys("doc.state.event.")
            .await
            .unwrap()
            .into_iter()
            .filter_map(|k| k.strip_prefix("doc.state.event.")?.parse::<u64>().ok())
            .filter(|&seq| seq > through)
            .collect();
        seqs.sort_unstable();
        if seqs.len() == 3 {
            break seqs;
        }
        deliver(&bus, &c, next_issue).await;
        next_issue += 1;
    };
    let r1_first = bus.gate(&format!("get:doc.state.event.{:020}", seqs[0]));
    let pause_r1 = bus.gate(&format!("get:doc.state.event.{:020}", seqs[1]));
    let (mut tickets, asked) = ask_to_stop(&c, &first).await;
    r1_first.reached().await;
    r1_first.open();
    clock.advance(Duration::seconds(1));
    pause_r1.reached().await;
    // Minute 1: round 1 reports 1 of 3 events, setting the two-hour deadline to minute 121.
    renewals(&c, &clock, 1).await;
    let r1 = get(&c, "handoff.progress").await;
    assert_eq!(r1["request"], asked.value["request"]);
    assert_eq!(r1["progress"]["whole"], false);
    assert_eq!(r1["progress"]["size"], 3);
    assert_eq!(r1["progress"]["done"], 1);

    // Stay in round 1 for an hour (to minute 61) with no further progress, then queue
    // 3 more events so round 2 has the exact same size (3 > 1) and reports at minute 62.
    renewals(&c, &clock, 60).await;
    let mut next_seqs = Vec::new();
    for _ in 0..3 {
        next_seqs.push(deliver(&bus, &c, next_issue).await);
        next_issue += 1;
    }
    // Pause round 2 before its 3rd event (done = 2 of 3, higher than round 1's 1).
    let r2_first = bus.gate(&format!("get:doc.state.event.{:020}", next_seqs[0]));
    let r2_second = bus.gate(&format!("get:doc.state.event.{:020}", next_seqs[1]));
    let pause_r2 = bus.gate(&format!("get:doc.state.event.{:020}", next_seqs[2]));
    pause_r1.open();
    r2_first.reached().await;
    r2_first.open();
    clock.advance(Duration::seconds(1));
    r2_second.reached().await;
    r2_second.open();
    clock.advance(Duration::seconds(1));
    pause_r2.reached().await;
    // Minute 62: round 2 reports 2 of 3 events with a new round ID.
    renewals(&c, &clock, 1).await;
    let r2 = get(&c, "handoff.progress").await;
    assert_eq!(r2["request"], asked.value["request"]);
    assert_eq!(r2["progress"]["whole"], false);
    assert_eq!(r2["progress"]["size"], 3);
    assert_eq!(r2["progress"]["done"], 2);
    assert_ne!(r2["progress"]["round"], r1["progress"]["round"]);

    // Advance past minute 121 (60 more minutes to minute 122, an hour before a reset at
    // minute 62 would expire). If round 2 had reset the timer, the first wait would still
    // be open past the 5-minute select below.
    renewals(&c, &clock, 60).await;
    first.unbounded_send(()).unwrap();
    let again = tokio::select! {
        biased;
        again = tickets.try_next() => again.unwrap().unwrap(),
        () = renewals(&c, &clock, 5) => panic!("an equal-sized round extended the handoff wait"),
    };
    assert_ne!(again.value["request"], asked.value["request"]);
    deliver(&bus, &c, next_issue).await;
    assert_eq!(writer(&c).await, original);
    // Let the standby finish and take over on the second handoff request.
    pause_r2.open();
    old.await.unwrap().unwrap();
    deliver(&bus, &c, next_issue + 1).await;
    assert_eq!(get(&c, "event.writer").await["fold"], "new");
    new.abort();
}
