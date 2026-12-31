//! The history read beside a running writer of another fold.
use super::*;
use hgl_ai_kit::clock::ScriptedClock;
use hgl_ai_state::{BesideReads, Round, Shown};
use saved::{entries, issue, overwrite, saved_folds, usable};
use std::collections::BTreeSet;

/// The writer, and one that reads beside it on a connection of its own name.
fn pair() -> (MemoryHub, Ctx, Ctx, Arc<rejection::RejectOnce>) {
    let (bus, old) = context();
    bus.grant("standby", "doc.state.>");
    let counted = rejection::RejectOnce::new(Arc::new(bus.connect("standby")));
    let new = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    (bus, old, new, counted)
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
    let ok = |file: &&String| {
        let name = file.rsplit('/').nth(2).unwrap_or_default();
        file.contains(".examples/ok/") && name.starts_with("evt.")
    };
    let (mut last, mut taken) = (0, 0);
    for (i, file) in inputs::CONTRACTS.keys().filter(ok).enumerate() {
        let mut wire: Value = serde_json::from_str(&inputs::CONTRACTS[file]).unwrap();
        wire["env"]["id"] = json!(format!("event-{i}"));
        let place = Place::new("EVT", i as u64 + 1);
        let Ok(m) = Message::decode(&serde_json::to_vec(&wire).unwrap(), place) else {
            continue;
        };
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

// The writer lists the parts, then the other names one of them.
#[tokio::test]
async fn the_writer_removes_no_part_that_a_picture_saved_beside_it_names() {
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
    let (bus, old, new, _) = pair();
    let first = of("old");
    events(&first, &old).await;
    let mut unnamed = 0;
    for key in there.hub.doc_keys("doc.state.picture.").await.unwrap() {
        if !key.contains(".head.") && old.hub.doc_get(&key).await.unwrap().is_none() {
            let part = there.hub.doc_get(&key).await.unwrap().unwrap();
            old.hub.doc_create(&key, part.value).await.unwrap();
            unnamed += 1;
        }
    }
    assert!(unnamed > 0);
    let stray = "doc.state.picture.0";
    old.hub.doc_create(stray, json!({"text":""})).await.unwrap();

    let removing = bus.gate(&format!("get:{stray}"));
    let ((), ()) = tokio::join!(apply(&first, &old, issue(103), 3), async {
        removing.reached().await;
        old.hub.doc_create(entry, later).await.unwrap();
        assert_eq!(round(&of("new"), &new).await, read(4, 4));
        removing.open();
    });
    let head = get(&old, "picture.head.new").await;
    for section in head["sections"].as_array().unwrap() {
        for part in section["parts"].as_array().unwrap() {
            get(&old, &format!("picture.{}", part.as_str().unwrap())).await;
        }
    }
    // The next save removes the rest.
    apply(&first, &old, issue(104), 4).await;
    assert_eq!(saved_folds(&old).await, ["new", "old"]);
}

#[tokio::test]
async fn the_setting_limits_the_reads_of_the_index() {
    let clock = ScriptedClock::at_epoch();
    let bus = MemoryHub::new(Arc::new(clock.clone()));
    let counted = rejection::RejectOnce::new(Arc::new(bus.connect("state")));
    let c = Ctx {
        unit: "state".into(),
        hub: counted.clone(),
    };
    // The writer has no limit, whatever the setting is.
    let limit = BesideReads::new(2).unwrap();
    let first = of("old");
    for seq in 1..=4 {
        apply(&first, &c, issue(100 + seq), seq).await;
    }
    entries(&counted);
    let second = Projector::configured(Shown::default(), limit);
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
