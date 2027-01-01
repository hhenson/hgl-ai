//! EVT is deleted and made again, and its places start anew. What the row has
//! of the EVT before tells nothing against a label or an assignment of today's
//! (#6487, #6520).
use super::late_state::{unwritten, written};
use super::review::routing::upgrade;
use super::room::{assigned, end, label, roomy};
use super::*;

fn remake(p: &Player) {
    p.clock.advance(chrono::Duration::seconds(1));
    p.hub.remake_stream("EVT");
}

fn sent(p: &Player, kind: &str) -> Vec<Message> {
    let all = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    all.filter(|m| m.env.kind == kind).collect()
}

async fn give(ctx: &Ctx, m: &Message) {
    assert_eq!(dispatch().handle(ctx, m).await, Handled::Done);
}

async fn row(ctx: &Ctx) -> Value {
    let pool = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
    pool.unwrap().value["row"].clone()
}

/// The labels of the task at this place. Without a complexity it cannot start.
fn labelled(m: &Message, seq: u64, id: &str, complete: bool) -> Message {
    let mut m = m.clone();
    m.place.seq = seq;
    m.env.id = id.into();
    if !complete {
        let names = m.body["names"].as_array_mut().unwrap();
        names.retain(|n| !n.as_str().unwrap().starts_with("complexity:"));
    }
    m
}

/// What an earlier version did not save of the row.
async fn older(p: &Player, edit: impl FnOnce(&mut Value)) {
    revise(p, "coordinator", "doc.coordinator.pool", |pool| {
        edit(&mut pool["row"]);
    })
    .await;
}

fn drop_key(v: &mut Value, key: &str) {
    assert!(v.as_object_mut().unwrap().remove(key).is_some(), "{key}");
}

#[tokio::test]
async fn a_label_of_a_later_evt_is_in_force_from_any_place() {
    for (place, marked) in [(20, true), (20, false), (60, true), (80, true)] {
        let (mut p, unit, ctx, m) = setup().await;
        roomy(&p, 2).await;
        let answering = p.answer_requests(&unit).await;
        let old = labelled(&m, 60, "labels-1", false);
        fold(&p, &old).await;
        give(&ctx, &old).await;
        assert_eq!(assigned(&p), Vec::<u64>::new());
        if !marked {
            older(&p, |row| drop_key(row, "labels_in")).await;
        }

        remake(&p);
        let new = labelled(&m, place, "labels-2", true);
        fold(&p, &new).await;
        for _ in 0..2 {
            give(&ctx, &new).await;
            assert_eq!(assigned(&p), [2385], "{place} {marked}");
        }
        // One of the same EVT that comes late changes nothing.
        give(&ctx, &labelled(&m, place - 1, "labels-3", false)).await;
        let row = row(&ctx).await;
        assert_eq!(row["work"]["labels_at"], place);
        assert_eq!(row["work"]["class"], "complex");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The document of state is of the EVT before, with a higher place.
#[tokio::test]
async fn a_label_of_a_later_evt_waits_for_a_document_from_after_that_was_made() {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 2).await;
    let answering = p.answer_requests(&unit).await;
    let old = labelled(&m, 60, "labels-1", false);
    let doc = unwritten(&p, &old).await;
    written(&p, doc).await;
    give(&ctx, &old).await;
    remake(&p);
    let new = labelled(&m, 20, "labels-2", true);
    give(&ctx, &new).await;
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    assert_eq!(assigned(&p), Vec::<u64>::new());
    assert_eq!(sent(&p, "evt.coordinator.decision").len(), 0);

    revise(&p, "state", "doc.state.task.hgl-ai.2385", |doc| {
        doc["folded"] = json!({"place":new.place.seq,"id":new.env.id});
    })
    .await;
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    let wake = sent(&p, "evt.coordinator.decision").remove(0);
    assert_eq!(wake.body["rule"], "task-caught-up");
    for _ in 0..2 {
        give(&ctx, &wake).await;
        assert_eq!(assigned(&p), [2385]);
    }
    assert!(answering.findings().is_empty());
}

/// N is 1, and 77 waits since 60 of an EVT that has gone.
#[tokio::test]
async fn room_goes_to_the_oldest_label_across_evts() {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 1).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    give(&ctx, &label(&p, &m, 60, ("hgl-ai", 77)).await).await;
    remake(&p);
    give(&ctx, &label(&p, &m, 20, ("hgl-ai", 66)).await).await;
    assert_eq!(assigned(&p), [2385]);
    let end = end(&m, 30, false);
    for _ in 0..2 {
        give(&ctx, &end).await;
        assert_eq!(assigned(&p), [2385, 77]);
    }
    assert!(answering.findings().is_empty());
}

/// An offer at 60 was refused, and one at 20 was replaced, in an EVT that has
/// gone. Neither says anything of an offer of today's, however far that goes by now.
#[tokio::test]
async fn an_offer_of_an_earlier_evt_holds_back_none_of_todays() {
    for (marked, place, filled) in [
        (true, 20, false),
        (false, 20, false),
        (false, 20, true),
        (false, 60, true),
    ] {
        let (p, unit, ctx, m) = setup().await;
        roomy(&p, 1).await;
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        give(&ctx, &label(&p, &m, 60, ("hgl-ai", 77)).await).await;
        assert_eq!(assigned(&p), [2385]);
        older(&p, |row| {
            assert_eq!(row["task"]["issue"], 77);
            let of = row["labels_in"].clone();
            assert!(of["created"].is_string());
            row["unassigned"] = json!({"at":60,"why":"no","offered":true,"told":true});
            if marked {
                row["unassigned"]["at_in"] = of.clone();
                row["replaced"] = json!([{"seq":20,"origin":of}]);
            } else {
                row["replaced_offers"] = json!([20]);
            }
        })
        .await;
        remake(&p);
        if filled {
            upgrade(&p, 70);
        }
        let end = end(&m, place, false);
        for _ in 0..2 {
            give(&ctx, &end).await;
            assert_eq!(assigned(&p), [2385, 77], "{marked} {place} {filled}");
        }
        assert!(answering.findings().is_empty());
    }
}

/// The process that saved the row again before EVT was made anew goes on after that.
#[tokio::test]
async fn a_refused_offer_that_a_running_process_keeps_holds_back_none_of_todays() {
    for place in [20, 60] {
        let (p, unit, ctx, m) = setup().await;
        roomy(&p, 1).await;
        let answering = p.answer_requests(&unit).await;
        let d = dispatch();
        let waits = label(&p, &m, 60, ("hgl-ai", 77)).await;
        for m in [&m, &waits] {
            assert_eq!(d.handle(&ctx, m).await, Handled::Done);
        }
        upgrade(&p, 70);
        older(&p, |row| {
            assert_eq!(row["task"]["issue"], 77);
            row["unassigned"] = json!({"at":60,"why":"no","offered":true,"told":true});
        })
        .await;
        // A late label saves the row, and tells nothing of the offer.
        let late = labelled(&waits, 59, "labels-late", true);
        assert_eq!(d.handle(&ctx, &late).await, Handled::Done);
        let kept = row(&ctx).await["unassigned"].clone();
        assert_eq!((&kept["at"], &kept["at_in"]), (&json!(60), &Value::Null));

        remake(&p);
        upgrade(&p, 70);
        let end = end(&m, place, false);
        for _ in 0..2 {
            assert_eq!(d.handle(&ctx, &end).await, Handled::Done);
            assert_eq!(assigned(&p), [2385, 77], "{place}");
        }
        assert!(answering.findings().is_empty());
    }
}

/// NOTES keeps the note of the first assignment, whose text can be the same.
#[tokio::test]
async fn an_assignment_at_the_place_of_an_earlier_one_has_ids_of_its_own() {
    for cut in [false, true] {
        let (mut p, unit, ctx, m) = setup().await;
        roomy(&p, 2).await;
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        assert_eq!(assigned(&p), [2385]);

        remake(&p);
        let other = label(&p, &m, m.place.seq, ("hgl-ai", 77)).await;
        if cut {
            p.hub.cut("evt.coordinator.decision", 0);
            let first = dispatch().handle(&ctx, &other).await;
            assert!(matches!(first, Handled::Stuck(_)), "{first:?}");
        }
        for _ in 0..2 {
            give(&ctx, &other).await;
        }
        assert_eq!(assigned(&p), [2385, 77], "{cut}");
        let notes = sent(&p, "note.assign");
        let step = |note: &Message| note.env.about.as_ref().unwrap().step.clone().unwrap();
        for note in &notes {
            let key = note.env.id.strip_prefix("assign-").unwrap();
            assert_eq!(step(note), format!("route-{key}"));
        }
        assert_ne!(step(&notes[0]), step(&notes[1]));
        // Each try of a step has its ID, and so has its decision.
        let mut binds = sent(&p, "req.bridge.bind");
        binds.retain(|b| b.body["worker"]["issue"] == 77);
        assert!(!binds.is_empty());
        assert!(binds.iter().all(|b| b.body["step"] == step(&notes[1])));
        let decided = sent(&p, "evt.coordinator.decision");
        assert_eq!(decided.len(), 1);
        assert_eq!(decided[0].env.id, step(&notes[1]));
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The same task is assigned again with the same words, by a row that was made anew.
#[tokio::test]
async fn one_task_is_assigned_once_at_one_place_of_each_evt() {
    let (mut p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    let mut keys = Vec::new();
    for round in 1..3 {
        let new = labelled(&m, 20, &format!("labels-{round}"), true);
        fold(&p, &new).await;
        p.hub.cut("evt.coordinator.decision", 0);
        let first = dispatch().handle(&ctx, &new).await;
        assert!(matches!(first, Handled::Stuck(_)), "{first:?}");
        for _ in 0..2 {
            give(&ctx, &new).await;
        }
        let notes = sent(&p, "note.assign");
        assert_eq!(notes.len(), round);
        assert_eq!(notes[0].body, notes[round - 1].body);
        let key = notes[round - 1].env.id.strip_prefix("assign-").unwrap();
        let step = format!("route-{key}");
        assert!(!keys.contains(&step));
        // The cut try and the next one ask for one and the same bind.
        let mut binds = sent(&p, "req.bridge.bind");
        binds.retain(|b| b.body["step"] == step);
        assert_eq!(binds.len(), 2);
        let decided = sent(&p, "evt.coordinator.decision");
        assert_eq!(decided.len(), 1);
        assert_eq!(decided[0].env.id, step);
        keys.push(step);

        let pool = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
        let revision = pool.unwrap().revision;
        let own = p.connect("coordinator");
        own.doc_delete("doc.coordinator.pool", revision)
            .await
            .unwrap();
        remake(&p);
    }
    assert_eq!(sent(&p, "req.bridge.bind").len(), 4);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn an_assignment_that_an_earlier_version_saved_keeps_its_ids() {
    let (p, unit, ctx, mut m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    inject(&p, &mut m);
    fold(&p, &m).await;
    p.hub.cut("evt.coordinator.decision", 0);
    let first = dispatch().handle(&ctx, &m).await;
    assert!(matches!(first, Handled::Stuck(_)), "{first:?}");
    older(&p, |row| {
        drop_key(row, "labels_in");
        drop_key(&mut row["pending"], "mark");
        drop_key(&mut row["pending"], "trigger_in");
    })
    .await;
    for _ in 0..2 {
        give(&ctx, &m).await;
    }
    let ids = |kind: &str| {
        let sent = sent(&p, kind).into_iter();
        sent.map(|m| m.env.id).collect::<Vec<_>>()
    };
    let place = m.place.seq;
    assert_eq!(ids("evt.coordinator.decision"), [format!("route-{place}")]);
    assert_eq!(ids("note.assign"), [format!("assign-{place}")]);
    assert!(answering.findings().is_empty());
}
