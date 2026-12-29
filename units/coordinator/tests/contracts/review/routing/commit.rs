//! A refused commit goes back to its worker, once (#4243).
use super::*;

const PLACE: &str = "home-path at src/report.rs:84";

fn turn_id(id: &str) -> String {
    format!("20261220T100000Z-host-a-{id}")
}

/// The role says it before the turn's end, so the bridge shows it running.
async fn refused(p: &Player, id: &str) -> Message {
    let taken: Vec<_> = notes(p).into_iter().map(|n| n.env.id).collect();
    revise(p, "bridge.host-a", IMPL, |d| {
        d["turn"] = json!({"id":turn_id(id),"started_at":"20261220T100000Z",
            "notes":taken,"end_id":format!("{id}-end"),"binding":1});
    })
    .await;
    let mut m = event("roles/evt.roles.blocked.v1.examples/ok/commit-refused", 0);
    m.env.id = format!("refused-{id}");
    m.env.seat = None;
    let seat: Seat = serde_json::from_value(worker().unwrap()).unwrap();
    m.env.seat_parts = Some(seat.into());
    m.body["commit_refused"]["turn"] = json!(turn_id(id));
    inject(p, &mut m);
    m
}

async fn over(p: &Player) {
    revise(p, "bridge.host-a", IMPL, |d| {
        d.as_object_mut().unwrap().remove("turn");
    })
    .await;
}

/// The bridge ends that turn: no crash, and its round end is owed.
async fn blocked_end(p: &Player, id: &str) -> Message {
    over(p).await;
    turn(p, "ended", id, |m| {
        m.body["outcome"] = json!("blocked");
        m.body["forge_has"] = json!(false);
        m.body["owed_host"] = json!("host-a");
        m.body.as_object_mut().unwrap().remove("end_head");
    })
}

fn notes(p: &Player) -> Vec<Message> {
    all(p, "note.sendback")
}

fn parks(p: &Player) -> Vec<Message> {
    let mut all = decisions(p, "park");
    all.retain(|m| m.body["rule"] == "commit-refused");
    all
}

/// Nothing else came of it: no repeat of the request, and no escalation.
fn quiet(p: &Player) {
    assert!(all(p, "note.assign").is_empty());
    assert!(told(p).is_empty(), "{:?}", told(p));
}

#[tokio::test]
async fn a_refused_commit_goes_back_once_to_the_same_worker_with_its_places() {
    let (mut p, unit, ctx) = coding().await;
    let said = refused(&p, "one").await;
    for _ in 0..2 {
        play(&ctx, &said).await;
        // Its turn still runs.
        assert!(notes(&p).is_empty());
    }
    let end = blocked_end(&p, "one").await;
    for m in [&end, &end, &said] {
        play(&ctx, m).await;
        assert_eq!(notes(&p).len(), 1);
    }
    let note = notes(&p).remove(0);
    assert_eq!(json!(note.env.recipient()), worker().unwrap());
    let text = note.body["text"].as_str().unwrap();
    for part in [PLACE, "leftover-file at src/report.rs.orig", "demo#12"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    let steps = decisions(&p, "sendback");
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].body["rule"], "commit-refused");
    assert_eq!(steps[0].body["trigger"], said.place.seq);
    assert_eq!(steps[0].body["worker"], worker().unwrap());
    assert_eq!(steps[0].body["note"]["id"], note.env.id);
    let step = &note.env.about.as_ref().unwrap().step;
    assert_eq!(step.as_ref(), Some(&steps[0].env.id));
    assert!(parks(&p).is_empty());
    assert!(all(&p, "req.bridge.bind").is_empty());
    quiet(&p);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// The bridge runs the owed round end alone, right after the turn.
#[tokio::test]
async fn a_round_end_that_runs_alone_does_not_take_up_the_send_back() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &refused(&p, "one").await).await;
    let end = blocked_end(&p, "one").await;
    let running = |d: &mut Value| {
        d["turn"] = json!({"id":turn_id("alone"),"started_at":"20261220T100000Z",
            "notes":[],"end_id":"alone-end","binding":1});
    };
    revise(&p, "bridge.host-a", IMPL, running).await;
    play(&ctx, &end).await;
    let started = turn(&p, "started", "alone", |m| m.body["notes"] = json!([]));
    play(&ctx, &started).await;
    assert!(notes(&p).is_empty());
    over(&p).await;
    let alone = turn(&p, "no-model-round-end-alone", "alone-end", |m| {
        m.body["id"] = json!(turn_id("alone"));
        m.body["outcome"] = json!("blocked");
        m.body["forge_has"] = json!(false);
    });
    play(&ctx, &alone).await;
    assert_eq!(notes(&p).len(), 1);
    quiet(&p);
}

/// Where the run failed too, the refusal goes back in place of the request.
#[tokio::test]
async fn a_refused_commit_of_a_failed_turn_is_not_run_again_unchanged() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &refused(&p, "one").await).await;
    over(&p).await;
    let end = failed(&p, "one", |_| ());
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!(notes(&p).len(), 1);
    }
    quiet(&p);
}

#[tokio::test]
async fn a_lower_refusal_in_a_new_evt_parks_until_a_clean_turn() {
    use super::super::landing::restored::remake;
    let (p, _, ctx) = coding().await;
    upgrade(&p, 58);
    play(&ctx, &refused(&p, "first").await).await;
    play(&ctx, &blocked_end(&p, "first").await).await;
    let original = decisions(&p, "sendback").remove(0);
    remake(&p);
    upgrade(&p, 18);
    let second = refused(&p, "second").await;
    for _ in 0..2 {
        play(&ctx, &second).await;
    }
    play(&ctx, &blocked_end(&p, "second").await).await;
    assert_eq!((notes(&p).len(), parks(&p).len()), (1, 1));
    play(&ctx, &turn(&p, "ended", "clean", |_| ())).await;
    play(&ctx, &second).await;
    upgrade(&p, 58);
    play(&ctx, &refused(&p, "third").await).await;
    let end = blocked_end(&p, "third").await;
    play(&ctx, &end).await;
    play(&ctx, &end).await;
    assert_eq!((notes(&p).len(), parks(&p).len()), (2, 1));
    let next = decisions(&p, "sendback").remove(0);
    assert_eq!(next.body["trigger"], original.body["trigger"]);
    assert_ne!(next.env.id, original.env.id);
}

#[tokio::test]
async fn a_second_refusal_parks_the_task_for_a_change_until_a_clean_turn() {
    let (mut p, unit, ctx) = coding().await;
    for id in ["one", "two"] {
        play(&ctx, &refused(&p, id).await).await;
        play(&ctx, &blocked_end(&p, id).await).await;
    }
    assert_eq!((notes(&p).len(), parks(&p).len()), (1, 1));
    let park = parks(&p).remove(0);
    assert_eq!(park.body["for"], "change");
    assert_eq!(park.body["state"], "applied");
    assert!(reason(&park).contains(PLACE), "{}", reason(&park));
    assert!(reason(&park).contains(&turn_id("two")));
    // One that fails as well is not run again either.
    play(&ctx, &refused(&p, "three").await).await;
    over(&p).await;
    play(&ctx, &failed(&p, "three", |_| ())).await;
    assert_eq!((notes(&p).len(), parks(&p).len()), (1, 2));
    quiet(&p);

    let clean = turn(&p, "ended", "clean-1", |_| ());
    play(&ctx, &clean).await;
    play(&ctx, &refused(&p, "four").await).await;
    play(&ctx, &blocked_end(&p, "four").await).await;
    assert_eq!((notes(&p).len(), parks(&p).len()), (2, 2));
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_turn_ended_on_purpose_takes_the_send_back_with_it() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &refused(&p, "one").await).await;
    over(&p).await;
    let end = failed(&p, "one", |m| {
        m.body["ending"] = json!({"kind":"controller-ended","reason":"stop"});
    });
    for _ in 0..2 {
        play(&ctx, &end).await;
    }
    assert!(notes(&p).is_empty());
    assert_eq!(told(&p).len(), 1);
    assert_eq!(told(&p)[0].body["rule"], "turn-failed");
}

/// A round end that is over its tries says so without `commit_refused`.
#[tokio::test]
async fn a_block_that_is_no_refusal_goes_to_the_controller_as_before() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &blocked(&p, "busy-1", worker())).await;
    assert!(notes(&p).is_empty() && parks(&p).is_empty());
    assert_eq!(told(&p)[0].body["rule"], "worker-blocked");
}

#[tokio::test]
async fn a_cut_at_any_write_gives_one_send_back_and_one_decision() {
    for (point, after) in [
        ("doc.coordinator.pool", 0),
        ("doc.coordinator.pool", 1),
        ("inbox", 0),
        ("inbox-ack", 0),
        ("evt.coordinator.decision", 0),
    ] {
        let (p, _, ctx) = coding().await;
        let said = refused(&p, "one").await;
        over(&p).await;
        // The turn is over already, so this event sends it.
        stopped(&p, &ctx, &said, point, after).await;
        for _ in 0..2 {
            play(&ctx, &said).await;
        }
        let out = (notes(&p).len(), decisions(&p, "sendback").len());
        assert_eq!(out, (1, 1), "{point} {after}");
        quiet(&p);
    }
}
