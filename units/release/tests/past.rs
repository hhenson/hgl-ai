//! The ways past each stall of a run (hgl-ai#4783), each from the stalled state to the work
//! that goes on, on the kit's hub in memory. Time is the scripted clock's. Those that need a
//! proven cut are in `prove.rs`.

use chrono::Duration;
use futures::FutureExt as _;
use hgl_ai_kit::service::Status;
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply,
    clock::utc_stamp,
    command::{Ctx, WithValue},
    hub::HubError,
    way::{Check, State as Said},
};
use hgl_ai_release::{
    command::{self, Cmd},
    prepare::{Act, Asked, Started, Word},
    run, status,
    way::{self, Order},
};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/world.rs"]
mod world;
use world::{Bench, step};

const RUN: &str = "doc.release.run.hgraph";
const HEARD: &str = "doc.release.heard.hgraph";
const ACTED: &str = "doc.release.acted.act-1";

/// hgraph with 0.9.41 out and a landing since.
fn hgraph() -> Bench {
    let bench = Bench::new();
    bench.settings("retry_for = \"1m\"\nretry_every = \"1m\"");
    let old = bench.world.land("hgraph", "Old (#2)", &[]);
    let at = bench.now() - Duration::days(1);
    bench.world.publish("hgraph", "0.9.41", &old, at);
    bench.world.land("hgraph", "New (#3)", &[]);
    bench
}

/// Its run `ask-1` has stopped at its limit, since the forge could not be read.
async fn stopped() -> Bench {
    let bench = hgraph();
    let unit = bench.preparer();
    unit.start("hgraph", "ask-1", None).await.unwrap();
    bench.world.down(Some("no route"));
    unit.advance_all().await;
    bench.clock.advance(Duration::minutes(1));
    unit.advance_all().await;
    let run = bench.run("hgraph").await;
    assert_eq!(run["stop"]["command"], "hgl-ai release again hgraph");
    bench.world.down(None);
    bench
}

fn asked<'a>(id: &'a str, act: Act<'a>) -> Asked<'a> {
    Asked {
        id,
        repo: "hgraph",
        run: None,
        version: None,
        reason: Some("by the test"),
        act,
    }
}

async fn does(bench: &Bench, id: &str, act: Act<'_>) {
    bench.act(id, "hgraph", act).await;
}

async fn refuses(bench: &Bench, asked: &Asked<'_>) -> String {
    match bench.preparer().act(asked).await.unwrap() {
        Started::No(why) => why,
        Started::Yes => panic!("it was done"),
    }
}

/// Write over a document that is there.
async fn spoil(bench: &Bench, key: &str, value: Value) {
    let unit = bench.unit();
    let old = unit.doc_get(key).await.unwrap().unwrap();
    unit.doc_update(key, value, old.revision).await.unwrap();
}

async fn shown(bench: &Bench) -> (String, Value) {
    let operator = bench.bus.connect("operator");
    let checks = Ok(bench.preparer().checks());
    match status::status(&operator, &bench.list, &checks).await {
        Ok(done) => (done.text, done.value),
        Err(e) => {
            let e = e.downcast_ref::<WithValue>().unwrap();
            (e.text.clone(), e.value.clone())
        }
    }
}

// --- again ------------------------------------------------------------------------------

#[tokio::test]
async fn a_run_that_stopped_goes_on_with_a_new_limit() {
    let bench = stopped().await;
    does(&bench, "again-1", Act::Again).await;
    let run = bench.run("hgraph").await;
    assert_eq!(
        (&run["stop"], &run["state"]),
        (&Value::Null, &json!("preparing"))
    );
    let stopped = run["steps"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(stopped["state"], "open");
    assert!(stopped["tries"].is_null() && stopped["until"].is_null());
    bench.preparer().advance_all().await;
    let run = bench.run("hgraph").await;
    assert_eq!(step(&run, "needs")["state"], "done");
    assert!(run["proofs"].is_array() || run["steps"].as_array().unwrap().len() > 2);
    // It has not stopped now, so there is nothing to do again.
    let why = refuses(&bench, &asked("again-2", Act::Again)).await;
    assert!(why.contains("has not stopped"), "{why}");
}

/// The answer was lost after the act: the same request does not lift a later stop.
#[tokio::test]
async fn a_request_that_comes_twice_acts_once() {
    let bench = stopped().await;
    bench.world.down(Some("no route"));
    does(&bench, "again-1", Act::Again).await;
    for _ in 0..2 {
        bench.preparer().advance_all().await;
        bench.clock.advance(Duration::minutes(1));
    }
    let later = bench.run("hgraph").await;
    assert!(later["stop"].is_object());
    does(&bench, "again-1", Act::Again).await;
    assert_eq!(bench.run("hgraph").await, later);

    bench.world.down(None);
    does(&bench, "end-1", Act::Withdraw).await;
    bench
        .preparer()
        .start("hgraph", "ask-2", None)
        .await
        .unwrap();
    does(&bench, "end-1", Act::Withdraw).await;
    assert_eq!(bench.run("hgraph").await["state"], "preparing");
}

/// Others came between, and the unit starts anew each time: neither what was done nor what was
/// refused is done to a later stop.
#[tokio::test]
async fn a_request_that_comes_again_after_others_acts_on_no_later_stop() {
    let bench = stopped().await;
    bench.world.down(Some("no route"));
    let stops = async || {
        for _ in 0..2 {
            bench.preparer().advance_all().await;
            bench.clock.advance(Duration::minutes(1));
        }
        let run = bench.run("hgraph").await;
        assert!(run["stop"].is_object());
        run
    };
    does(&bench, "again-1", Act::Again).await;
    let early = refuses(&bench, &asked("again-0", Act::Again)).await;
    stops().await;
    does(&bench, "again-2", Act::Again).await;
    let third = stops().await;
    for id in ["again-1", "again-2"] {
        does(&bench, id, Act::Again).await;
        assert_eq!(bench.run("hgraph").await, third, "{id}");
    }
    let why = refuses(&bench, &asked("again-0", Act::Again)).await;
    assert_eq!(why, early);
    assert_eq!(bench.run("hgraph").await, third);
}

/// A request was cut off before it acted, and another ended the run: it does not say that it
/// did what it did not.
#[tokio::test]
async fn a_request_that_was_overtaken_says_what_became_of_the_run() {
    let bench = stopped().await;
    bench.bus.cut(RUN, 0);
    let act = Act::Abandon("0.9.42");
    let error = bench.preparer().act(&asked("act-1", act)).await;
    assert!(error.unwrap_err().is::<HubError>());
    does(&bench, "end-1", Act::Withdraw).await;
    for _ in 0..2 {
        let why = refuses(&bench, &asked("act-1", act)).await;
        assert!(why.contains("0.9.42 is not abandoned"), "{why}");
    }
}

/// The same with `again`: the run ended with the stop that was to be lifted, and another run may
/// have come since.
#[tokio::test]
async fn an_again_that_was_overtaken_is_refused() {
    for next in [false, true] {
        let bench = stopped().await;
        bench.bus.cut(RUN, 0);
        let error = bench.preparer().act(&asked("act-1", Act::Again)).await;
        assert!(error.unwrap_err().is::<HubError>());
        does(&bench, "end-1", Act::Withdraw).await;
        if next {
            bench.prepare("hgraph", "ask-2").await;
        }
        let run = bench.run("hgraph").await;
        for _ in 0..2 {
            let why = refuses(&bench, &asked("act-1", Act::Again)).await;
            assert!(why.contains("is withdrawn"), "{why}");
        }
        assert_eq!(bench.run("hgraph").await, run);
    }
}

/// It was done and answered, and only that could not be written. It stays done also once another
/// run has taken the place of the one that it was for.
#[tokio::test]
async fn a_request_that_was_done_stays_done_after_the_next_run_began() {
    for act in [Act::Again, Act::Withdraw, Act::Abandon("0.9.42")] {
        let bench = stopped().await;
        bench.bus.cut(ACTED, 1);
        does(&bench, "act-1", act).await;
        let unit = bench.unit();
        let came = async || unit.doc_get(ACTED).await.unwrap().unwrap().value["came"].take();
        assert_eq!(came().await, "open", "{act:?}");
        if act == Act::Again {
            does(&bench, "end-1", Act::Withdraw).await;
        }
        bench.prepare("hgraph", "ask-2").await;
        assert_eq!(came().await, "done", "{act:?}");
        let run = bench.run("hgraph").await;
        does(&bench, "act-1", act).await;
        assert_eq!(bench.run("hgraph").await, run, "{act:?}");
    }
}

/// Every id that an envelope can have is one to remember a request by.
#[tokio::test]
async fn a_request_with_the_longest_id_acts_once() {
    for id in ["_".repeat(160), "-".repeat(160)] {
        let bench = stopped().await;
        does(&bench, &id, Act::Withdraw).await;
        bench.prepare("hgraph", "ask-2").await;
        does(&bench, &id, Act::Withdraw).await;
        assert_eq!(bench.run("hgraph").await["state"], "preparing");
    }
}

/// A run without an id is named by its revision. The run that comes after it has that very name
/// for its id: the late request does not end it, and a request can still name it.
#[tokio::test]
async fn a_name_by_the_revision_is_never_the_id_of_another_run() {
    let bench = stopped().await;
    spoil(
        &bench,
        RUN,
        json!({ "state": "preparing", "version": "0.9.42" }),
    )
    .await;
    let read = async || {
        let doc = run::of(&bench.unit(), "hgraph").await.unwrap().unwrap();
        run::handle(&doc)
    };
    let name = read().await;
    let named = |id, run| Asked {
        run: Some(run),
        version: Some("0.9.42"),
        ..asked(id, Act::Withdraw)
    };
    let does = async |asked: &Asked<'_>| bench.preparer().act(asked).await.unwrap();
    assert_eq!(does(&named("end-1", &name)).await, Started::Yes);
    let next = bench.prepare("hgraph", &name).await;
    assert_eq!(
        (&next["id"], &next["version"]),
        (&json!(name), &json!("0.9.42"))
    );
    let why = refuses(&bench, &named("end-2", &name)).await;
    assert!(why.contains("any more"), "{why}");
    let own = read().await;
    assert_eq!(does(&named("end-3", &own)).await, Started::Yes);
}

/// The hub goes away at each write of a request, and the request comes again after a restart.
#[tokio::test]
async fn a_request_that_is_cut_off_anywhere_is_finished_by_the_next_try() {
    let acts = [Act::Again, Act::Withdraw, Act::Abandon("0.9.42")];
    for act in acts {
        for key in [ACTED, RUN] {
            let bench = stopped().await;
            bench.bus.cut(key, 0);
            let error = bench.preparer().act(&asked("act-1", act)).await;
            assert!(error.unwrap_err().is::<HubError>(), "{act:?} {key}");
            does(&bench, "act-1", act).await;
            let run = bench.run("hgraph").await;
            let state = match act {
                Act::Again => "preparing",
                Act::Withdraw => "withdrawn",
                Act::Abandon(_) => "abandoned",
            };
            assert_eq!(run["state"], state, "{act:?} {key}");
            assert_eq!(run["stop"].is_null(), act == Act::Again, "{act:?} {key}");
        }
        // It was done, and only that could not be written.
        let bench = stopped().await;
        bench.bus.cut(ACTED, 1);
        let _ = bench.preparer().act(&asked("act-1", act)).await;
        let run = bench.run("hgraph").await;
        does(&bench, "act-1", act).await;
        assert_eq!(bench.run("hgraph").await, run, "{act:?}");
    }
}

// --- withdraw and abandon ------------------------------------------------------------------

#[tokio::test]
async fn a_run_that_is_withdrawn_makes_room_for_the_next() {
    let bench = stopped().await;
    let why = bench.refused("hgraph", None).await;
    assert!(
        why.contains("`hgl-ai release withdraw hgraph` ends it"),
        "{why}"
    );
    // One that the sender did not read is left alone.
    let other = Asked {
        run: Some("ask-0"),
        ..asked("end-1", Act::Withdraw)
    };
    let why = refuses(&bench, &other).await;
    assert!(why.contains("not ask-0 any more"), "{why}");
    does(&bench, "end-2", Act::Withdraw).await;
    let run = bench.run("hgraph").await;
    assert_eq!(run["reason"], "by the test");
    assert_eq!(run["ended_at"], utc_stamp(bench.now()));
    let why = refuses(&bench, &asked("end-3", Act::Withdraw)).await;
    assert!(why.contains("the last one is withdrawn"), "{why}");
    let next = bench.prepare("hgraph", "ask-2").await;
    assert_eq!(
        (&next["state"], &next["version"]),
        (&json!("preparing"), &json!("0.9.42"))
    );
    assert_eq!(step(&next, "needs")["state"], "done");
}

#[tokio::test]
async fn an_abandoned_number_is_passed_over_by_the_next_run() {
    let bench = stopped().await;
    let why = refuses(&bench, &asked("end-1", Act::Abandon("0.9.41"))).await;
    assert!(why.contains("is for 0.9.42"), "{why}");
    // A pre-tag `publishing` run (no `tag` step yet) can still be withdrawn; once `tag` is
    // recorded it may have its tag, so `withdraw` is refused and names `abandon`.
    bench
        .change("hgraph", |run| {
            run["state"] = json!("publishing");
            run["steps"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "name": "tag", "state": "open", "at": "20261224T060000Z" }));
        })
        .await;
    let why = refuses(&bench, &asked("end-2", Act::Withdraw)).await;
    assert!(
        why.contains("`hgl-ai release abandon hgraph 0.9.42`"),
        "{why}"
    );
    does(&bench, "end-3", Act::Abandon("0.9.42")).await;
    let run = bench.run("hgraph").await;
    let number = &run["abandoned"][0];
    assert_eq!(
        (&number["version"], &number["commit"]),
        (&json!("0.9.42"), &run["commit"])
    );
    let next = bench.prepare("hgraph", "ask-2").await;
    assert_eq!(next["version"], "0.9.43");
    assert_eq!(next["abandoned"], run["abandoned"]);
}

/// The request names the version that its sender read. The run can have another by now, under
/// the same id, once its cut has moved.
#[tokio::test]
async fn a_request_for_another_version_of_the_run_is_refused() {
    let bench = stopped().await;
    let before = bench.run("hgraph").await;
    for (id, act) in [("act-1", Act::Again), ("act-2", Act::Withdraw)] {
        let other = Asked {
            run: Some("ask-1"),
            version: Some("0.9.41"),
            ..asked(id, act)
        };
        let why = refuses(&bench, &other).await;
        assert!(why.contains("is for 0.9.42"), "{why}");
    }
    assert_eq!(bench.run("hgraph").await, before);
    let own = Asked {
        version: Some("0.9.42"),
        ..asked("act-3", Act::Withdraw)
    };
    let went = bench.preparer().act(&own).await.unwrap();
    assert_eq!(went, Started::Yes);
}

/// The reason is another's text: what is secret in it is in no part of the run, nor in the next.
#[tokio::test]
async fn a_reason_is_masked_wherever_the_run_has_it() {
    let bench = stopped().await;
    let act = Asked {
        reason: Some("It failed with DB_PASSWORD=hunter2"),
        ..asked("end-1", Act::Abandon("0.9.42"))
    };
    let went = bench.preparer().act(&act).await.unwrap();
    assert_eq!(went, Started::Yes);
    let run = bench.run("hgraph").await;
    let masked = "It failed with [redacted]";
    assert_eq!(run["reason"], masked);
    assert_eq!(run["abandoned"][0]["reason"], masked);
    let next = bench.prepare("hgraph", "ask-2").await;
    assert!(!next.to_string().contains("hunter2"), "{next}");
}

/// A question that is open ends with its run.
#[tokio::test]
async fn a_withdrawn_run_withdraws_its_question() {
    let bench = stopped().await;
    let ask = |run: &mut Value| {
        run["question"] = json!({
            "id": "q-0123abcd", "version": run["version"], "commit": run["commit"],
            "stored_at": "20261224T060000Z",
        });
        run["state"] = json!("asked");
    };
    bench.change("hgraph", ask).await;
    does(&bench, "end-1", Act::Withdraw).await;
    let run = bench.run("hgraph").await;
    assert_eq!(
        run["question"]["withdrawn"]["reason"],
        "the run is withdrawn"
    );
}

#[tokio::test]
async fn what_is_not_released_here_has_no_run_to_end() {
    let bench = hgraph();
    let why = refuses(&bench, &asked("end-1", Act::Withdraw)).await;
    assert!(why.contains("hgraph has no run"), "{why}");
    let synced = Asked {
        repo: "hgl_spec",
        ..asked("end-2", Act::Withdraw)
    };
    let why = refuses(&bench, &synced).await;
    assert!(why.contains("only synced"), "{why}");
}

// --- What cannot be read --------------------------------------------------------------------

/// The run's document cannot be read: the operator is told once, with the command, and that
/// one makes room. No number that can be read is lost.
#[tokio::test]
async fn a_run_that_cannot_be_read_is_ended_and_the_next_one_goes_on() {
    let bench = stopped().await;
    let bad = json!({
        "repo": "hgraph", "id": "ask-1", "state": "no state", "version": "0.9.42",
        "abandoned": [
            { "version": "0.9.43", "at": "20261220T000000Z" }, { "version": 7 },
        ],
    });
    spoil(&bench, RUN, bad).await;
    for _ in 0..2 {
        bench.preparer().advance_all().await;
    }
    assert_eq!(bench.causes(), ["stopped", "unread run"]);
    let ends = "hgl-ai release withdraw hgraph";
    assert_eq!(bench.alerts()[1].2["command"], ends);
    let (text, value) = shown(&bench).await;
    assert!(text.contains(&format!("    {ends}\n")), "{text}");
    assert_eq!(value["releases"][0]["stops"][0]["command"], ends);
    for why in [
        bench.refused("hgraph", None).await,
        refuses(&bench, &asked("again-1", Act::Again)).await,
    ] {
        assert!(
            why.contains("cannot be read") && why.contains(ends),
            "{why}"
        );
    }

    does(&bench, "end-1", Act::Withdraw).await;
    let run = bench.run("hgraph").await;
    assert_eq!(
        (&run["id"], &run["state"]),
        (&json!("ask-1"), &json!("withdrawn"))
    );
    let reason = run["reason"].as_str().unwrap();
    assert!(reason.contains("could not be read"), "{reason}");
    let next = bench.prepare("hgraph", "ask-2").await;
    assert_eq!(next["abandoned"].as_array().unwrap().len(), 1);
    assert_eq!(next["version"], "0.9.44");
}

/// Its tag may be there: only `abandon` ends it, with the number that the operator names.
#[tokio::test]
async fn an_unreadable_run_that_may_have_its_tag_is_abandoned() {
    let bench = stopped().await;
    spoil(&bench, RUN, json!({ "state": "publishing", "version": 42 })).await;
    let why = refuses(&bench, &asked("end-1", Act::Withdraw)).await;
    assert!(
        why.contains("`hgl-ai release abandon hgraph VERSION`"),
        "{why}"
    );
    // It has no id either: a request has to name what it read, and nothing else.
    let why = refuses(&bench, &asked("end-2", Act::Abandon("0.9.42"))).await;
    assert!(why.contains("has to name it"), "{why}");
    let doc = run::of(&bench.unit(), "hgraph").await.unwrap().unwrap();
    let read = run::handle(&doc);
    spoil(&bench, RUN, doc.value).await;
    let named = |id, run| Asked {
        run: Some(run),
        ..asked(id, Act::Abandon("0.9.42"))
    };
    let why = refuses(&bench, &named("end-3", &read)).await;
    assert!(why.contains("any more"), "{why}");
    let doc = run::of(&bench.unit(), "hgraph").await.unwrap().unwrap();
    let read = run::handle(&doc);
    for _ in 0..2 {
        let went = bench.preparer().act(&named("end-4", &read)).await.unwrap();
        assert_eq!(went, Started::Yes);
    }
    let next = bench.prepare("hgraph", "ask-2").await;
    assert_eq!(next["version"], "0.9.43");
}

/// No number that was abandoned is given again, whatever else its row or the run has lost.
#[tokio::test]
async fn an_abandoned_number_outlives_what_was_lost_with_it() {
    let of = |state: &str, abandoned: Value| {
        json!({
            "repo": "hgraph", "id": "ask-1", "state": state, "started_at": 7,
            "version": "0.9.42", "ended_at": "20261220T000000Z", "abandoned": abandoned,
        })
    };
    let row = json!([{ "version": "0.9.42", "at": "yesterday", "commit": 7, "reason": "late" }]);
    for (bad, reason) in [
        (of("withdrawn", row), json!("late")),
        (of("abandoned", json!([{ "version": 7 }])), Value::Null),
        (of("abandoned", json!("lost")), Value::Null),
    ] {
        let bench = stopped().await;
        spoil(&bench, RUN, bad).await;
        does(&bench, "end-1", Act::Withdraw).await;
        let run = bench.run("hgraph").await;
        let kept = &run["abandoned"];
        assert_eq!(kept.as_array().unwrap().len(), 1, "{kept}");
        assert_eq!(kept[0]["version"], "0.9.42");
        assert_eq!(kept[0]["reason"], reason);
        let next = bench.prepare("hgraph", "ask-2").await;
        assert_eq!(next["version"], "0.9.43");
    }
}

/// The settings do not name the repository, and its run cannot be read: the operator is told
/// once, over looks and restarts, and `health` says so with the command. The run is left as it
/// is. Once it can be read that stop is over, so the next time is told anew.
#[tokio::test]
async fn an_unreadable_run_that_the_settings_do_not_name_is_told_once() {
    let bench = hgraph();
    bench.prepare("hgraph", "ask-1").await;
    std::fs::write(bench.file(), "[release.prepare]\nserves = []\n").unwrap();
    let good = bench.run("hgraph").await;
    let of = |state: &str| json!({ "state": state, "version": "0.9.42", "id": "ask-1" });
    for (times, state, ends) in [
        (1, "no state", "hgl-ai release withdraw hgraph"),
        (2, "publishing", "hgl-ai release abandon hgraph 0.9.42"),
    ] {
        spoil(&bench, RUN, of(state)).await;
        // Each is the unit after a restart, and looks more than once.
        for _ in 0..2 {
            let unit = bench.preparer();
            for _ in 0..2 {
                unit.advance_all().await;
                bench.clock.advance(Duration::hours(1));
            }
            let checks = unit.checks();
            let check = checks.iter().find(|c| c.name == "run-hgraph").unwrap();
            assert_eq!(check.fix.as_deref(), Some(ends));
            assert!(check.detail.contains("cannot be read"), "{}", check.detail);
            assert!(check.detail.contains("`serves`"), "{}", check.detail);
        }
        assert_eq!(bench.causes(), vec!["unread run"; times]);
        assert_eq!(bench.alerts()[times - 1].2["command"], ends);
        let doc = bench.unit().doc_get(RUN).await.unwrap().unwrap();
        assert_eq!(doc.value, of(state));
        spoil(&bench, RUN, good.clone()).await;
        bench.preparer().advance_all().await;
        assert_eq!(bench.causes().len(), times);
    }
}

/// Both the document and the service's checks say that the run cannot go on: it is one stop, with
/// what the settings lack and with the command by the document as it is now.
#[tokio::test]
async fn an_unreadable_run_that_the_settings_do_not_name_is_one_stop() {
    let bench = hgraph();
    bench.prepare("hgraph", "ask-1").await;
    std::fs::write(bench.file(), "[release.prepare]\nserves = []\n").unwrap();
    let of = |state: &str| json!({ "state": state, "version": "0.9.42", "id": "ask-1" });
    spoil(&bench, RUN, of("no state")).await;
    let unit = bench.preparer();
    unit.advance_all().await;
    let checks = Ok(unit.checks());
    let operator = bench.bus.connect("operator");
    for (state, ends) in [
        ("no state", "hgl-ai release withdraw hgraph"),
        // It has changed since the service looked.
        ("publishing", "hgl-ai release abandon hgraph 0.9.42"),
    ] {
        spoil(&bench, RUN, of(state)).await;
        let shown = status::status(&operator, &bench.list, &checks).await;
        let shown = shown.unwrap_err();
        let shown = shown.downcast_ref::<WithValue>().unwrap();
        let rows = shown.value["releases"].as_array().unwrap();
        let row = rows.iter().find(|r| r["repo"] == "hgraph").unwrap();
        let stops = row["stops"].as_array().unwrap().iter();
        let stops: Vec<_> = stops.filter(|s| s["step"] == "run").collect();
        assert_eq!(stops.len(), 1, "{stops:?}");
        assert_eq!(stops[0]["command"], ends);
        let reason = stops[0]["reason"].as_str().unwrap();
        for part in [
            "cannot be read",
            "`serves` of [release.prepare] does not name hgraph",
        ] {
            assert!(reason.contains(part), "{reason}");
        }
        assert_eq!(
            shown.text.matches("stop at run").count(),
            1,
            "{}",
            shown.text
        );
        assert_eq!(
            shown.text.matches("hgl-ai release ").count(),
            1,
            "{}",
            shown.text
        );
    }
}

/// What the forge said cannot be read either. The one stop has that too, with since when.
#[tokio::test]
async fn a_run_that_cannot_be_read_or_named_shows_what_else_holds_its_looks_up() {
    let heard = "doc.release.heard.hgraph";
    let bench = hgraph();
    bench.prepare("hgraph", "ask-1").await;
    std::fs::write(bench.file(), "[release.prepare]\nserves = []\n").unwrap();
    spoil(&bench, RUN, json!({ "state": "no state", "id": "ask-1" })).await;
    let bad = json!({ "said": 1 });
    bench.unit().doc_create(heard, bad).await.unwrap();
    let unit = bench.preparer();
    let since = format!("Also, since {} ", utc_stamp(bench.now()));
    unit.advance_all().await;
    bench.clock.advance(Duration::minutes(1));
    unit.advance_all().await;
    let operator = bench.bus.connect("operator");
    let shown = status::status(&operator, &bench.list, &Ok(unit.checks())).await;
    let shown = shown.unwrap_err();
    let shown = shown.downcast_ref::<WithValue>().unwrap();
    let rows = shown.value["releases"].as_array().unwrap();
    let row = rows.iter().find(|r| r["repo"] == "hgraph").unwrap();
    let stops = row["stops"].as_array().unwrap().iter();
    let stops: Vec<_> = stops.filter(|s| s["step"] == "run").collect();
    assert_eq!(stops.len(), 1, "{stops:?}");
    let reason = stops[0]["reason"].as_str().unwrap();
    let unnamed = "`serves` of [release.prepare] does not name hgraph";
    for part in ["The run cannot be read", unnamed, &since, heard] {
        assert!(reason.contains(part), "{part}: {reason}");
        assert!(shown.text.contains(part), "{part}: {}", shown.text);
    }
    assert_eq!(shown.text.matches("stop at run").count(), 1);
}

/// The hub goes away at each write around that alert: it still goes out once.
#[tokio::test]
async fn the_alert_of_a_run_that_is_not_named_goes_out_once_over_a_cut() {
    let stops = "doc.release.stops.run.hgraph";
    for (name, after) in [(stops, 0), ("evt.release.stopped", 0), (stops, 1)] {
        let bench = hgraph();
        bench.prepare("hgraph", "ask-1").await;
        std::fs::write(bench.file(), "[release.prepare]\nserves = []\n").unwrap();
        spoil(&bench, RUN, json!({ "state": "no state" })).await;
        bench.bus.cut(name, after);
        // Not left until `look_every`: it is tried again as what fails is.
        let next = bench.preparer().advance_all().await;
        assert_eq!(next, bench.now() + Duration::minutes(1), "{name} {after}");
        for _ in 0..2 {
            bench.preparer().advance_all().await;
        }
        assert_eq!(bench.causes(), ["unread run"], "{name} {after}");
    }
}

// --- base: what GitHub's last tag stands for ---------------------------------------------

const BASE: &str = "doc.release.base.hgraph";

/// hgraph with three landings, the second and the third with one tree where there are
/// `several`, and GitHub's tag 0.9.41 on a commit of its own: with that tree, or with one that
/// no landing has.
fn unknown(several: bool) -> (Bench, [String; 3]) {
    let bench = Bench::new();
    let world = &bench.world;
    let at = bench.now() - Duration::days(1);
    let lost = world.land("hgraph", "Lost (#1)", &[]);
    let first = world.land("hgraph", "One (#2)", &[]);
    let second = world.land("hgraph", "Two (#3)", &[]);
    let of = if several { &second } else { &lost };
    world.publish_sync("hgraph", "0.9.41", of, at);
    world.forget("hgraph", &lost);
    let third = world.land("hgraph", "Three (#4)", &[]);
    if several {
        world.like("hgraph", &second);
    }
    (bench, [first, second, third])
}

fn word<'a>(id: &'a str, seq: u64, commit: &'a str, tag: &'a str) -> Word<'a> {
    Word {
        id,
        seq,
        repo: "hgraph",
        commit,
        tag,
    }
}

async fn says(bench: &Bench, word: &Word<'_>) -> Result<(), String> {
    bench.preparer().base(word).await.unwrap()
}

async fn cannot_start(bench: &Bench) -> String {
    let started = bench.preparer().start("hgraph", "no-1", None).await;
    format!("{:#}", started.unwrap_err())
}

fn landings(run: &Value) -> Vec<&str> {
    let changes = run["changes"].as_array().unwrap().iter();
    changes.map(|c| c["commit"].as_str().unwrap()).collect()
}

/// Each of the two stalls, by the service: `status` shows the way with the reason, a wrong word
/// is refused, the right one lets the next run start, and the record has the tag and the commit.
#[tokio::test]
async fn a_tag_that_says_no_landing_is_passed_by_the_operators_word() {
    for several in [false, true] {
        let (bench, [first, second, third]) = unknown(several);
        let mut running = bench.start().await;
        let operator = bench.bus.connect("operator");
        let show = async || {
            let synced = status::synced(&operator, Duration::seconds(10)).await;
            let done = status::status(&operator, &bench.list, &synced).await;
            done.unwrap()
        };
        let command = "hgl-ai release override base hgraph COMMIT 0.9.41 --reason REASON";
        let wait = Duration::minutes(5);
        let why = bench
            .ask_service(
                &mut running,
                command::prepare(&operator, "hgraph", None, wait),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(why.contains(command), "{why}");
        let shown = show().await;
        let row = &shown.value["releases"].as_array().unwrap()[..];
        let row = row.iter().find(|r| r["repo"] == "hgraph").unwrap();
        let stops = row["stops"].as_array().unwrap();
        let stops: Vec<_> = stops.iter().filter(|s| s["step"] == "start").collect();
        assert_eq!(stops.len(), 1, "{stops:?}");
        assert_eq!(stops[0]["command"], command);
        let reason = stops[0]["reason"].as_str().unwrap();
        let of = if several { "2 landings" } else { "never had" };
        assert!(reason.contains(of), "{reason}");
        assert!(shown.text.contains(&format!("    {command}\n")));

        // As it is typed, with the operator's commit.
        let order_of = |commit: &str, tag: &str| {
            let typed = command.replace("COMMIT", commit).replace("0.9.41", tag);
            let typed: Vec<_> = typed.split(' ').skip(3).collect();
            way::parse(&typed).unwrap()
        };
        for (commit, tag, why) in [
            ("e".repeat(40), "0.9.41", "no landing of the forge's main"),
            (second.clone(), "0.9.40", "is 0.9.41, not 0.9.40"),
        ] {
            let order = order_of(&commit, tag);
            let refused = bench
                .ask_service(&mut running, way::send(&operator, &order))
                .await
                .unwrap_err()
                .to_string();
            assert!(refused.contains(why), "{refused}");
        }
        let doc = bench.unit().doc_get(BASE).await.unwrap().unwrap();
        assert!(doc.value["said"].is_null());
        let order = order_of(&second, "0.9.41");
        let done = bench
            .ask_service(&mut running, way::send(&operator, &order))
            .await
            .unwrap();
        assert!(
            done.text.contains("release prepare hgraph"),
            "{}",
            done.text
        );
        let events = bench.bus.stored().into_iter();
        let mut events = events.filter(|m| m.subject == "evt.release.override");
        let record = events.next_back().unwrap().decode().unwrap().body;
        assert_eq!(
            (&record["way"], &record["outcome"]),
            (&json!("base"), &json!("done"))
        );
        let item = json!({ "repo": "hgraph", "head": second, "tag": "0.9.41" });
        assert_eq!(record["item"], item);
        assert!(!show().await.text.contains("stop at start"));

        bench
            .ask_service(
                &mut running,
                command::prepare(&operator, "hgraph", None, wait),
            )
            .await
            .unwrap();
        let run = bench.run("hgraph").await;
        assert_eq!(landings(&run), [&third]);
        assert_eq!(run["since"]["tag"], "0.9.41");
        assert!(!landings(&run).contains(&first.as_str()));
        // What the run counts from is fixed.
        let order = order_of(&first, "0.9.41");
        let refused = bench
            .ask_service(&mut running, way::send(&operator, &order))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("`hgl-ai release withdraw hgraph`"),
            "{refused}"
        );
    }
}

/// The tick meets it too, and the next look by the list does not hide it while it is there.
#[tokio::test]
async fn a_tag_that_says_no_landing_stays_in_health_until_it_does() {
    let (bench, [_, second, _]) = unknown(true);
    bench.clock.advance(Duration::days(30));
    let unit = bench.preparer();
    let fix = || {
        let checks = unit.checks().into_iter();
        let mut of = checks.filter(|c| c.name == "start-hgraph");
        let fix = of.next().map(|c| c.fix.unwrap());
        assert!(of.next().is_none());
        fix
    };
    assert!(!unit.start_due("tick-1").await.is_empty());
    assert!(fix().unwrap().contains("override base hgraph"));
    // Another trouble does not say that this one is past.
    bench.world.down(Some("no route"));
    unit.start_due("tick-2").await;
    assert!(fix().unwrap().contains("override base hgraph"));
    bench.world.down(None);
    let said = unit.base(&word("say-1", 1, &second, "0.9.41")).await;
    assert_eq!(said.unwrap(), Ok(()));
    assert_eq!(fix(), None);
    unit.start_due("tick-3").await;
    assert_eq!(bench.run("hgraph").await["id"], "tick-3");
}

/// It counts for the tag and the commit that it was on, and not where the tag says it itself.
#[tokio::test]
async fn the_operators_word_counts_for_that_tag_alone() {
    let (bench, [first, second, third]) = unknown(false);
    assert_eq!(
        says(&bench, &word("say-1", 1, &second, "0.9.41")).await,
        Ok(())
    );
    let at = bench.now();
    // The next tag is on a commit that the forge never had either.
    let lost = bench.world.land("hgraph", "Lost (#5)", &[]);
    bench.world.publish_sync("hgraph", "0.9.42", &lost, at);
    bench.world.forget("hgraph", &lost);
    let why = cannot_start(&bench).await;
    assert!(why.contains("base hgraph COMMIT 0.9.42"), "{why}");
    let old = says(&bench, &word("say-2", 2, &second, "0.9.41")).await;
    assert!(old.unwrap_err().contains("is 0.9.42, not 0.9.41"));
    // One that is a landing's needs no word, and takes none.
    bench.world.publish("hgraph", "0.9.43", &first, at);
    let own = says(&bench, &word("say-3", 3, &third, "0.9.43")).await;
    let own = own.unwrap_err();
    assert!(
        own.contains(&format!("stands for the landing {first}")),
        "{own}"
    );
    let run = bench.prepare("hgraph", "ask-1").await;
    assert_eq!(landings(&run), [&second, &third]);
}

/// The tag was put on another commit: what was said of the first is not said of that, and it does
/// not come back in the place of a later word when the tag does.
#[tokio::test]
async fn a_word_on_a_tag_that_was_moved_counts_no_more() {
    let (bench, [first, second, third]) = unknown(false);
    let say = async |id, seq, commit: &str| {
        let went = says(&bench, &word(id, seq, commit, "0.9.41")).await;
        assert_eq!(went, Ok(()), "{id}");
    };
    say("say-1", 1, &second).await;
    bench.world.move_tag("hgraph", "0.9.41", &"d".repeat(40));
    assert!(cannot_start(&bench).await.contains("never had"));
    say("say-2", 2, &first).await;
    bench.world.move_tag("hgraph", "0.9.41", &"f".repeat(40));
    assert!(cannot_start(&bench).await.contains("never had"));
    say("say-3", 3, &first).await;
    let run = bench.prepare("hgraph", "ask-1").await;
    assert_eq!(landings(&run), [&second, &third]);
    // Under an open run the tag is not to move at all.
    bench.world.move_tag("hgraph", "0.9.41", &"d".repeat(40));
    let set = |run: &mut Value| run["steps"][0]["state"] = json!("open");
    bench.change("hgraph", set).await;
    bench.preparer().advance_all().await;
    let stop = bench.run("hgraph").await["stop"].take();
    assert!(
        stop["reason"]
            .as_str()
            .unwrap()
            .contains("when the run started")
    );
    assert_eq!(stop["command"], "hgl-ai release withdraw hgraph");
}

#[tokio::test]
async fn a_completed_version_step_does_not_hide_a_move_of_the_base_tag() {
    let bench = hgraph();
    let first = bench.world.land("hgraph", "First (#4)", &[]);
    let middle = bench.world.land("hgraph", "Middle (#5)", &[]);
    let last = bench.world.land("hgraph", "Last (#6)", &[]);
    bench
        .world
        .publish("hgraph", "0.9.42", &middle, bench.now());
    let run = bench.prepare("hgraph", "ask-1").await;
    assert_eq!(landings(&run), [&last]);
    assert_eq!(step(&run, "version")["state"], "done");
    bench.preparer().advance_all().await;
    assert!(bench.run("hgraph").await["stop"].is_null());
    bench.world.move_tag("hgraph", "0.9.42", &first);
    bench.preparer().advance_all().await;
    let run = bench.run("hgraph").await;
    assert_eq!(run["stop"]["command"], "hgl-ai release withdraw hgraph");
}

/// A word can be put right before a run starts. An earlier request that comes again, done or
/// not, changes nothing of the later one.
#[tokio::test]
async fn the_last_word_on_a_tag_is_in_force() {
    let (bench, [first, second, third]) = unknown(true);
    assert_eq!(
        says(&bench, &word("say-2", 2, &third, "0.9.41")).await,
        Ok(())
    );
    assert!(
        bench
            .refused("hgraph", None)
            .await
            .contains("nothing is new")
    );
    assert_eq!(
        says(&bench, &word("say-3", 3, &second, "0.9.41")).await,
        Ok(())
    );
    let said = async || bench.unit().doc_get(BASE).await.unwrap().unwrap().value["said"].take();
    let before = said().await;
    assert_eq!(
        says(&bench, &word("say-2", 2, &third, "0.9.41")).await,
        Ok(())
    );
    let early = says(&bench, &word("say-1", 1, &first, "0.9.41")).await;
    assert!(early.unwrap_err().contains("a later request, say-3"));
    assert_eq!(said().await, before);
    assert_eq!(landings(&bench.prepare("hgraph", "ask-1").await), [&third]);
}

/// hgl-compiler, whose version is in a file: `A` is what its tag stands for by the operator's
/// word, `B` came after it, and the run waits for the version. Then `C` lands with the very tree
/// of the tag, and the version after it. The run counts from `A` all the same.
#[tokio::test]
async fn a_run_counts_from_the_same_landing_to_its_end() {
    for held in [true, false] {
        let bench = Bench::new();
        let (world, repo) = (&bench.world, "hgl-compiler");
        let cargo = |version: &str| format!("[workspace.package]\nversion = \"{version}\"\n");
        let files = [
            ("Cargo.toml", &*cargo("2026.12.3")),
            ("HGRAPH_TAG", "0.9.41\n"),
        ];
        let a = world.land(repo, "A (#1)", &files);
        let b = world.land(repo, "B (#2)", &[]);
        let lost = world.land(repo, "Lost (#3)", &[]);
        let at = bench.now() - Duration::days(1);
        world.publish_sync(repo, "2026.12.3", &lost, at);
        world.forget(repo, &lost);
        world.land("hgraph", "Old (#2)", &[]);
        world.forge_tag("hgraph", "0.9.41");
        let _forge = bench.adaptor(None).await;
        let said = Word {
            repo,
            ..word("say-1", 1, &a, "2026.12.3")
        };
        assert_eq!(says(&bench, &said).await, Ok(()));
        let started = bench.preparer().start(repo, "ask-1", None).await;
        assert_eq!(started.unwrap(), Started::Yes);
        if held {
            bench.preparer().advance_all().await;
            assert_eq!(landings(&bench.run(repo).await), [&b]);
        }
        let c = world.land(repo, "C (#4)", &[]);
        world.like_tag(repo, "2026.12.3");
        let note = ("docs/releases/2026.12.4.md", "What is new.\n");
        let d = world.land(
            repo,
            "D (#5)",
            &[("Cargo.toml", &*cargo("2026.12.4")), note],
        );
        bench.preparer().advance_all().await;
        let run = bench.run(repo).await;
        if held {
            assert_eq!(landings(&run), [&b, &c, &d]);
            assert_eq!((&run["commit"], &run["stop"]), (&json!(d), &Value::Null));
        } else {
            // It was cut off before it fixed that. It does not go on from another one.
            assert_eq!(landings(&run), [&b]);
            let reason = run["stop"]["reason"].as_str().unwrap();
            assert!(reason.contains(&b) && reason.contains(&c), "{reason}");
            assert_eq!(
                run["stop"]["command"],
                format!("hgl-ai release withdraw {repo}")
            );
        }
    }
}

/// Two processes, as in a roll: one takes a word that puts the last one right, and the other
/// starts a run by the last one. The word is refused, or the run stops. Never do both go on.
#[tokio::test]
async fn a_word_and_a_start_beside_each_other_do_not_both_count() {
    for run_is_held in [true, false] {
        let (bench, [first, second, third]) = unknown(false);
        let hub = bench.unit();
        let row = "doc.release.landing.hgraph.3";
        let index = "doc.release.asked.hgraph.800";
        let asked = json!({ "commit": second, "issue": 800 });
        hub.doc_create(row, json!({ "asked": asked }))
            .await
            .unwrap();
        hub.doc_create(index, json!({ "row": row })).await.unwrap();
        let wrong = word("say-1", 1, &second, "0.9.41");
        assert_eq!(says(&bench, &wrong).await, Ok(()));
        // It has seen no run, and is about to write.
        let gate = bench.bus.gate(&format!("put:{BASE}"));
        let right = word("say-2", 2, &first, "0.9.41");
        let other = async {
            gate.reached().await;
            let unit = bench.preparer();
            let started = unit.start("hgraph", "ask-1", None).await.unwrap();
            assert_eq!(started, Started::Yes);
            if run_is_held {
                unit.advance_all().await;
            }
            gate.open();
        };
        let (went, ()) = tokio::join!(says(&bench, &right), other);
        bench.preparer().advance_all().await;
        let run = bench.run("hgraph").await;
        assert_eq!(landings(&run), [&third]);
        if run_is_held {
            assert!(went.unwrap_err().contains("has a run that is not over"));
            assert!(run["stop"].is_null());
        } else {
            assert_eq!(went, Ok(()));
            assert_eq!(run["stop"]["command"], "hgl-ai release withdraw hgraph");
            let kept = hub.doc_get(row).await.unwrap().unwrap();
            let mapping = hub.doc_get(index).await.unwrap().unwrap();
            assert_eq!(kept.value["asked"], asked);
            assert_eq!(mapping.value["row"], row);
            does(&bench, "end-1", Act::Withdraw).await;
            let next = bench.prepare("hgraph", "ask-2").await;
            assert_eq!(landings(&next), [&second, &third]);
            use hgl_ai_release::{reviews, revoked::Revoked, sources::Forge};
            let line = bench.world.line("hgraph", &third).await.unwrap();
            let landing = line.iter().find(|l| l.commit == second).unwrap();
            let revoked = Revoked::Unknown;
            let rows = reviews::Rows::direct(&hub, "hgraph");
            let review = reviews::review(&rows, Some(3), landing, &revoked);
            assert_eq!(review.await.unwrap().issue, Some(800));
        }
    }
}

/// Two deliveries of one request at once, one of which cannot read GitHub: what is written first
/// is the outcome of both, and the word counts only where it is taken.
#[tokio::test]
async fn two_deliveries_of_one_word_have_one_outcome() {
    for refusal_first in [true, false] {
        let (bench, [_, second, third]) = unknown(true);
        let gate = bench.bus.gate(&format!("create:{BASE}"));
        let word = word("say-1", 1, &second, "0.9.41");
        bench.world.down((!refusal_first).then_some("no route"));
        let other = async {
            gate.reached().await;
            bench.world.down(refusal_first.then_some("no route"));
            let went = says(&bench, &word).await;
            bench.world.down(None);
            gate.open();
            went
        };
        let (one, two) = tokio::join!(says(&bench, &word), other);
        assert_eq!(one, two);
        assert_eq!(one.is_err(), refusal_first, "{one:?}");
        // Also once more, when it could be taken.
        assert_eq!(says(&bench, &word).await, one);
        if refusal_first {
            assert!(cannot_start(&bench).await.contains("2 landings"));
        } else {
            assert_eq!(landings(&bench.prepare("hgraph", "ask-1").await), [&third]);
        }
    }
}

/// What the kit has recorded of a request leaves the document with the next one, so it does not
/// grow. A delivery that is late even then goes by the record.
#[tokio::test]
async fn a_word_that_is_recorded_is_kept_there_alone() {
    let (bench, [first, second, _]) = unknown(true);
    let mut running = bench.start().await;
    let operator = bench.bus.connect("operator");
    for (n, commit) in [&"e".repeat(40), &first, &second].into_iter().enumerate() {
        let words = format!("base hgraph {commit} 0.9.41 --reason why --id say-{n}");
        let order = way::parse(&words.split(' ').collect::<Vec<_>>()).unwrap();
        assert_eq!(
            bench
                .ask_service(&mut running, way::send(&operator, &order))
                .await
                .is_ok(),
            n > 0
        );
    }
    running.stop().await.unwrap();
    let doc = async || bench.unit().doc_get(BASE).await.unwrap().unwrap().value;
    let before = doc().await;
    assert_eq!(before["decided"], json!([{ "request": "say-2" }]));
    let late = says(&bench, &word("say-0", 99, &first, "0.9.41")).await;
    assert!(late.unwrap_err().contains("no landing"));
    assert_eq!(
        says(&bench, &word("say-1", 99, &first, "0.9.41")).await,
        Ok(())
    );
    assert_eq!(doc().await, before);
}

/// The document cannot be read: the tag stalls the start as before, and the way is the same.
#[tokio::test]
async fn a_word_that_cannot_be_read_is_said_anew() {
    let (bench, [_, second, third]) = unknown(true);
    assert_eq!(
        says(&bench, &word("say-1", 1, &second, "0.9.41")).await,
        Ok(())
    );
    spoil(&bench, BASE, json!({ "said": 7 })).await;
    assert!(cannot_start(&bench).await.contains("override base hgraph"));
    assert_eq!(
        says(&bench, &word("say-2", 2, &second, "0.9.41")).await,
        Ok(())
    );
    assert_eq!(landings(&bench.prepare("hgraph", "ask-1").await), [&third]);
}

/// The hub goes away at each write of the request, the kit's too. The service starts anew where
/// that ended it, and the request is done once, with one record and one event.
#[tokio::test]
async fn a_word_that_is_cut_off_at_any_write_is_taken_once() {
    let claim = "doc.release.override-claim.say-1";
    let record = "doc.release.override.say-1";
    for (name, after) in [
        (claim, 0),
        (BASE, 0),
        (record, 0),
        ("evt.release.override", 0),
        (claim, 1),
    ] {
        let (bench, [_, second, third]) = unknown(true);
        bench.bus.cut(name, after);
        let operator = bench.bus.connect("operator");
        let body = json!({
            "way": "base", "reason": "by the test",
            "item": { "repo": "hgraph", "head": second, "tag": "0.9.41" },
        });
        let until = bench.now() + Duration::hours(1);
        let ask = Draft::new("req.release.override", body).v(way::VERSION);
        let asked = operator.request(ask.id("say-1"), until);
        let serve = async {
            let mut starts = 1;
            let mut running = bench.start().await;
            let mut seen = 0;
            loop {
                let past = |s: &Status| !s.answered.is_empty() || s.deferred.len() > seen;
                let status = running.wait(past).await;
                if !status.answered.is_empty() {
                    return (running, starts);
                }
                if status.deferred.len() > seen {
                    seen = status.deferred.len();
                    bench.clock.advance(Duration::seconds(30));
                } else {
                    starts += 1;
                    running = bench.start().await;
                    seen = 0;
                }
            }
        };
        let (answer, (_running, starts)) = tokio::join!(asked, serve);
        let Answer::Reply(m) = answer.unwrap() else {
            panic!("no answer: {name} {after}")
        };
        let (_, reply) = Reply::of(&m.body).unwrap();
        assert_eq!(reply.state, Said::Done, "{name} {after}");
        assert_eq!(starts, if name == BASE { 1 } else { 2 }, "{name} {after}");
        let writes = bench.bus.writes();
        let of = |name: &str| writes.iter().filter(|w| w.name == name).count();
        assert_eq!((of(BASE), of(record)), (1, 1), "{name} {after}");
        let events = bench.bus.stored().into_iter();
        let events = events.filter(|m| m.subject == "evt.release.override");
        assert_eq!(events.count(), 1, "{name} {after}");
        assert_eq!(landings(&bench.prepare("hgraph", "ask-1").await), [&third]);
    }
}

// --- What no run's document says ------------------------------------------------------------

/// Why no run could be started is in `status` with its command, and so is a run that the
/// settings do not name.
#[tokio::test]
async fn status_names_what_only_the_service_knows() {
    let bench = hgraph();
    let unit = bench.preparer();
    let show = async || {
        let operator = bench.bus.connect("operator");
        let checks = Ok(unit.checks());
        let done = status::status(&operator, &bench.list, &checks).await;
        done.unwrap().text
    };
    bench.clock.advance(Duration::days(30));
    bench.world.down(Some("no route"));
    unit.start_due("tick-1").await;
    let text = show().await;
    assert!(
        text.contains("stop at start: no run could be started: "),
        "{text}"
    );
    assert!(
        text.contains("    hgl-ai release prepare hgraph\n"),
        "{text}"
    );

    bench.world.down(None);
    unit.start_due("tick-2").await;
    let done = bench.run("hgraph").await;
    assert_eq!(done["id"], "tick-2");
    let served = std::fs::read_to_string(bench.file()).unwrap();
    std::fs::write(bench.file(), "[release.prepare]\nserves = []\n").unwrap();
    unit.advance_all().await;
    let text = show().await;
    assert!(
        text.contains("stop at run: the run of hgraph waits: `serves`"),
        "{text}"
    );
    assert!(
        text.contains("    hgl-ai release withdraw hgraph\n"),
        "{text}"
    );
    // Either way past it: the setting, or the end of the run.
    std::fs::write(bench.file(), &served).unwrap();
    unit.advance_all().await;
    assert!(!show().await.contains("stop at run"));
    std::fs::write(bench.file(), "[release.prepare]\nserves = []\n").unwrap();
    does(&bench, "end-1", Act::Withdraw).await;
    unit.advance_all().await;
    assert!(!show().await.contains("stop at run"));
}

/// A tick could not start a run, and the operator then prepared one: nothing says any more that
/// none could be started, also by what the service said before.
#[tokio::test]
async fn a_run_that_was_started_by_hand_ends_what_kept_the_tick_from_it() {
    let bench = hgraph();
    std::fs::write(bench.file(), "[release.prepare]\nserves = [\"hgraph\"]\n").unwrap();
    let unit = bench.preparer();
    bench.clock.advance(Duration::days(30));
    bench.world.down(Some("no route"));
    assert_eq!(unit.start_due("tick-1").await.len(), 1);
    let of = |checks: &[Check]| checks.iter().any(|c| c.name == "start-hgraph");
    let before = unit.checks();
    assert!(of(&before));
    bench.world.down(None);
    let started = unit.start("hgraph", "ask-1", None).await.unwrap();
    assert_eq!(started, Started::Yes);
    assert!(!of(&unit.checks()));
    let operator = bench.bus.connect("operator");
    let done = status::status(&operator, &bench.list, &Ok(before)).await;
    let text = done.unwrap().text;
    assert!(!text.contains("no run could be started"), "{text}");
}

// --- The commands, by the service ---------------------------------------------------------

#[tokio::test]
async fn the_commands_take_a_run_past_its_stop() {
    let bench = stopped().await;
    let _running = bench.start().await;
    let operator = bench.bus.connect("operator");
    let act = |action, version: Option<&str>| command::Act {
        action,
        repo: "hgraph".into(),
        version: version.map(str::to_owned),
        reason: version.map(|_| "The workflow failed.".into()),
        wait: Duration::minutes(5),
    };
    let done = command::act(&operator, &act("again", None)).await.unwrap();
    assert!(done.text.contains("the run goes on"), "{}", done.text);
    bench
        .bus
        .until(|hub| {
            let writes = hub.writes();
            let last = writes.iter().rfind(|w| w.name == RUN).unwrap();
            last.value["stop"].is_null() && !last.value["needs"].is_null()
        })
        .await;
    // Without a run there is nothing to name, and none is asked for.
    let none = command::Act {
        repo: "hgl-compiler".into(),
        ..act("withdraw", None)
    };
    let refused = command::act(&operator, &none).await.unwrap_err();
    assert_eq!(refused.to_string(), "hgl-compiler has no run");
    let asked = || {
        let stored = bench.bus.stored().into_iter();
        let mut asked = stored.filter(|m| m.subject.starts_with("req.release.run"));
        asked.next_back().unwrap().decode().unwrap().body
    };
    assert_eq!(asked()["action"], "again");
    assert_eq!(
        (&asked()["run"], &asked()["version"]),
        (&json!("ask-1"), &json!("0.9.42"))
    );
    let ends = act("abandon", Some("0.9.42"));
    let done = command::act(&operator, &ends).await.unwrap();
    assert!(
        done.text.contains("0.9.42 is never used again"),
        "{}",
        done.text
    );
    assert_eq!(bench.run("hgraph").await["state"], "abandoned");
    let refused = command::act(&operator, &act("withdraw", None)).await;
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("the last one is abandoned"), "{refused}");
}

/// The forge says something of an issue of hgraph.
async fn forge_says(bench: &Bench, id: &str, body: Value) {
    let mut draft = Draft::new("evt.forge.issue", body).id(id);
    draft.about = serde_json::from_value(json!({ "repo": "hgraph" })).unwrap();
    bench.bus.connect("forge").publish(draft).await.unwrap();
}

/// Until so many events of issues are kept and not taken yet, after the first `past` writes.
async fn heard(bench: &Bench, past: usize, count: usize) {
    let is_it = |value: &Value| value["said"].as_array().is_some_and(|s| s.len() == count);
    let until = bench.bus.until(|hub| {
        let writes = hub.writes();
        let mut heard = writes.iter().filter(|w| w.name == HEARD).skip(past);
        heard.any(|w| is_it(&w.value))
    });
    until.await;
}

/// A look that is held at a fetch: an event of an issue is kept, what the operator asks for after
/// it is done, and so is what comes after that.
#[tokio::test]
async fn a_withdrawal_and_health_do_not_wait_for_a_long_look() {
    let bench = hgraph();
    let unit = bench.preparer();
    unit.start("hgraph", "ask-1", None).await.unwrap();
    let fetches = bench.world.hold_fetches("hgraph");
    let _running = bench.start().await;
    fetches.came().await;
    let body = json!({
        "kind": "issue-labelled", "number": 700, "created_at": "2026-12-24T05:00:00Z",
        "updated_at": "2026-12-24T06:00:00Z", "labels": [1], "names": ["release-blocker"],
    });
    forge_says(&bench, "issue-1", body).await;
    heard(&bench, 0, 1).await;
    // It gave up no look.
    assert!(fetches.came().now_or_never().is_none());
    let operator = bench.bus.connect("operator");
    let wait = Duration::minutes(5);
    let ends = command::Act {
        action: "withdraw",
        repo: "hgraph".into(),
        version: None,
        reason: None,
        wait,
    };
    command::act(&operator, &ends).await.unwrap();
    assert_eq!(bench.run("hgraph").await["state"], "withdrawn");
    let health = Draft::new("req.release.health", json!({}));
    let health = operator.request(health, bench.now() + wait).await.unwrap();
    assert!(matches!(health, Answer::Reply(_)));
}

/// What the forge said is taken between two looks too. That holds up no command either, and is
/// done after it.
#[tokio::test]
async fn a_withdrawal_does_not_wait_for_what_the_forge_said_to_be_taken() {
    let bench = stopped().await;
    let _running = bench.start().await;
    let closed = |n: u64| json!({ "kind": "issue-closed", "number": n, "closed_at": "2026-12-24T06:00:00Z" });
    forge_says(&bench, "issue-1", closed(700)).await;
    heard(&bench, 0, 1).await;
    heard(&bench, 1, 0).await;
    // The look at the start is over, and a run that has stopped gets no other.
    let gate = bench.bus.gate("get:doc.release.issues.hgraph");
    forge_says(&bench, "issue-2", closed(701)).await;
    gate.reached().await;
    let operator = bench.bus.connect("operator");
    let ends = command::Act {
        action: "withdraw",
        repo: "hgraph".into(),
        version: None,
        reason: None,
        wait: Duration::minutes(5),
    };
    command::act(&operator, &ends).await.unwrap();
    assert_eq!(bench.run("hgraph").await["state"], "withdrawn");
    heard(&bench, 3, 0).await;
}

/// Within one process, `override base` and `start` serialize their final writes under the
/// repository turn and revalidate both `doc.release.base.REPO` and `doc.release.run.REPO`:
/// neither commits against a superseded base or an already-opened run.
#[tokio::test]
async fn a_base_override_and_a_start_in_one_process_revalidate_both_documents() {
    // 1. `override base` passes the open-run check and blocks in its fetch; meanwhile a run
    // starts. Once the fetch finishes, `base` revalidates under the turn and is refused.
    let (bench, [first, second, _]) = unknown(false);
    assert_eq!(
        says(&bench, &word("say-1", 1, &second, "0.9.41")).await,
        Ok(())
    );
    let unit = bench.preparer();
    let fetches = bench.world.hold_fetches("hgraph");
    let w = word("say-2", 2, &first, "0.9.41");
    let mut saying = Box::pin(unit.base(&w));
    tokio::select! {
        done = &mut saying => panic!("base finished while fetch held: {done:?}"),
        () = fetches.came() => {}
    }
    fetches.stay_open();
    assert_eq!(
        unit.start("hgraph", "ask-1", None).await.unwrap(),
        Started::Yes
    );
    let refused = saying.await.unwrap().unwrap_err();
    assert!(refused.contains("has a run that is not over"), "{refused}");
    unit.advance_all().await;
    assert!(bench.run("hgraph").await["stop"].is_null());

    // 2. `start` reads the old base and blocks in its fetch; meanwhile `override base` updates
    // `doc.release.base.REPO`. Once the fetch finishes, `start` revalidates under the turn,
    // recomputes from the new base, and commits with no withdrawal at `hold`.
    let (bench, [first, second, third]) = unknown(false);
    assert_eq!(
        says(&bench, &word("say-1", 1, &second, "0.9.41")).await,
        Ok(())
    );
    let unit = bench.preparer();
    let fetches = bench.world.hold_fetches("hgraph");
    let mut starting = Box::pin(unit.start("hgraph", "ask-1", None));
    tokio::select! {
        done = &mut starting => panic!("start finished while fetch held: {done:?}"),
        () = fetches.came() => {}
    }
    fetches.stay_open();
    assert_eq!(
        unit.base(&word("say-2", 2, &first, "0.9.41"))
            .await
            .unwrap(),
        Ok(())
    );
    assert_eq!(starting.await.unwrap(), Started::Yes);
    let run = bench.run("hgraph").await;
    assert_eq!(landings(&run), [&second, &third]);
    unit.advance_all().await;
    assert!(bench.run("hgraph").await["stop"].is_null());
}

/// While `override base` is held at a forge fetch, `health` and commands on the same repository
/// (such as `override review-renew`) do not wait; once the fetch completes, the next retry
/// delivers the `done` outcome.
#[tokio::test]
async fn override_base_does_not_block_health_while_fetching() {
    let (bench, [_, second, _]) = unknown(true);
    let row = "doc.release.landing.hgraph.4";
    let rev = bench
        .unit()
        .doc_create(row, json!({ "asked": 1 }))
        .await
        .unwrap();
    let fetches = bench.world.hold_fetches("hgraph");
    let mut running = bench.start().await;
    let operator = bench.bus.connect("operator");
    let words = format!("base hgraph {second} 0.9.41 --reason why --id say-1");
    let order = way::parse(&words.split(' ').collect::<Vec<_>>()).unwrap();
    let mut send = Box::pin(way::send(&operator, &order));
    tokio::select! {
        done = &mut send => panic!("override base finished before fetch: {done:?}"),
        () = fetches.came() => {}
    }
    running.wait(|s| !s.deferred.is_empty()).await;
    let health = Draft::new("req.release.health", json!({}));
    let answer = operator
        .request(health, bench.now() + Duration::minutes(1))
        .await
        .unwrap();
    assert!(matches!(answer, Answer::Reply(_)));
    // A command on the very same repository does not wait for `override base`'s fetch either.
    let renew = format!("review-renew hgraph 4 --at {rev} --reason why --id ren-1");
    let renew = way::parse(&renew.split(' ').collect::<Vec<_>>()).unwrap();
    let renewed = way::send(&operator, &renew).await.unwrap();
    assert!(renewed.text.contains("done"), "{}", renewed.text);
    fetches.stay_open();
    bench
        .bus
        .until(|hub| hub.writes().iter().any(|w| w.name == BASE))
        .await;
    bench.clock.advance(Duration::seconds(30));
    let done = send.await.unwrap();
    assert!(done.text.contains("done"), "{}", done.text);
}

#[tokio::test]
async fn a_look_at_one_repository_goes_on_while_another_is_started() {
    let bench = hgraph();
    bench.world.land("hgl_std", "First", &[]);
    let unit = bench.preparer();
    unit.start("hgraph", "ask-1", None).await.unwrap();
    let fetches = bench.world.hold_fetches("hgraph");
    let mut look = Box::pin(unit.advance(bench.list.release("hgraph").unwrap()));
    assert!(look.as_mut().now_or_never().is_none());
    fetches.came().await;
    let started = unit.start("hgl_std", "ask-2", None).now_or_never();
    let started = started.expect("it waits for the look");
    assert_eq!(started.unwrap(), Started::Yes);
    // One that began anew would fetch again.
    assert!(look.as_mut().now_or_never().is_none());
    assert!(fetches.came().now_or_never().is_none());
    fetches.stay_open();
    look.await;
    assert_eq!(bench.run("hgl_std").await["id"], "ask-2");
}

/// A message that holds the others is set aside by the command, at the version that the
/// contract has, and given again once it can be acted on. An id can be a word that the kit
/// takes for its own option.
#[tokio::test]
async fn a_message_that_holds_the_others_is_set_aside_and_given_again() {
    for (id, word) in [
        ("tick-a", "tick-a"),
        ("--json", "--message=--json"),
        ("--request", "--message=--request"),
        ("--host-file", "--message=--host-file"),
        ("--message", "--message=--message"),
    ] {
        is_set_aside_and_given_again(id, word).await;
    }
}

/// The words of a whole command, by the kit's reader and then the unit's.
fn typed(command: &str) -> anyhow::Result<Cmd> {
    let words = command.strip_prefix("hgl-ai ").unwrap().split(' ');
    let words: Vec<_> = words.map(str::to_owned).collect();
    command::parse(&hgl_ai_kit::command::parse(&words, &mut std::io::empty())?)
}

async fn is_set_aside_and_given_again(id: &str, word: &str) {
    let bench = hgraph();
    std::fs::write(bench.file(), "[release.prepare]\nserves = [\"hgraph\"]\n").unwrap();
    bench.clock.advance(Duration::days(30));
    bench.bus.cut("doc.release.want.hgraph", 0);
    let mut running = bench.start().await;
    let scheduler = bench.bus.connect("scheduler");
    for (schedule, id) in [("release-prepare", id), ("watch", "tick-b")] {
        let body = json!({
            "schedule": schedule, "seq": 3, "due": utc_stamp(bench.now()),
            "not_after": utc_stamp(bench.now() + Duration::hours(1)),
        });
        let event = Draft::new("evt.scheduler.tick", body).id(id);
        scheduler.publish(event).await.unwrap();
    }
    running.wait(|s| s.stuck.is_some()).await;
    let operator = bench.bus.connect("operator");
    // `status` names it once, with the command as it is typed.
    let show = async || {
        let synced = status::synced(&operator, Duration::seconds(10)).await;
        let done = status::status(&operator, &bench.list, &synced).await;
        done.unwrap()
    };
    let shown = show().await;
    let skip = format!("hgl-ai release override skip {word} --reason REASON");
    assert_eq!(
        shown.text.matches(id).count(),
        if id == "--message" { 3 } else { 2 },
        "{}",
        shown.text
    );
    assert!(
        shown.text.contains(&format!("    {skip}\n")),
        "{}",
        shown.text
    );
    let stuck = &shown.value["stuck"];
    assert_eq!(
        (&stuck["message"], &stuck["command"]),
        (&json!(id), &json!(skip))
    );
    let reason = stuck["reason"].as_str().unwrap();
    assert!(!reason.is_empty(), "{reason}");
    assert!(shown.text.contains(reason), "{}", shown.text);
    let order = |way: &str| {
        let command = skip.replacen("skip", way, 1);
        let Cmd::Override(order) = typed(&command).unwrap() else {
            panic!("{command}")
        };
        assert_eq!(order.body["item"], json!({ "id": id }));
        order
    };
    let done = way::send(&operator, &order("skip")).await.unwrap();
    assert!(
        done.text.starts_with(&format!("skip {id}: done")),
        "{}",
        done.text
    );
    running
        .wait(|s| s.handled.iter().any(|h| h.1 == "tick-b"))
        .await;
    assert!(show().await.value["stuck"].is_null());
    let done = way::send(&operator, &order("unskip")).await.unwrap();
    assert!(
        done.text.starts_with(&format!("unskip {id}: done")),
        "{}",
        done.text
    );
    bench.wait_run_id("hgraph", id).await;
    assert_eq!(bench.run("hgraph").await["id"], id);
}

/// The version before this one set the message aside by v2, and was stopped before it recorded
/// that. This one finishes it, and the message can be given again.
#[tokio::test]
async fn a_skip_that_the_last_version_left_half_done_is_finished() {
    let bench = hgraph();
    bench.bus.cut("doc.release.want.hgraph", 0);
    std::fs::write(bench.file(), "[release.prepare]\nserves = [\"hgraph\"]\n").unwrap();
    bench.clock.advance(Duration::days(30));
    let start = || bench.start();
    let mut running = start().await;
    let body = json!({
        "schedule": "release-prepare", "seq": 3, "due": utc_stamp(bench.now()),
        "not_after": utc_stamp(bench.now() + Duration::hours(1)),
    });
    let tick = Draft::new("evt.scheduler.tick", body).id("tick-a");
    bench.bus.connect("scheduler").publish(tick).await.unwrap();
    running.wait(|s| s.stuck.is_some()).await;
    bench.bus.cut("doc.release.override.skip-1", 0);
    let operator = bench.bus.connect("operator");
    let ask = |way: &str, item: Value, id: &str| {
        let body = json!({ "way": way, "item": item, "reason": "by the test" });
        let draft = Draft::new("req.release.override", body).v(2).id(id);
        operator.request(draft, bench.now() + Duration::hours(1))
    };
    let state = |answer: Result<Answer, HubError>| {
        let Answer::Reply(m) = answer.unwrap() else {
            panic!("no answer")
        };
        Reply::of(&m.body).unwrap().1.state
    };
    let again = async {
        // The cut ends the service, with the aside written and no record.
        running.wait(|_| false).await;
        assert!(
            bench
                .unit()
                .doc_get("doc.release.aside.tick-a")
                .await
                .unwrap()
                .is_some()
        );
        start().await
    };
    let (skipped, _running) = tokio::join!(ask("skip", json!({ "id": "tick-a" }), "skip-1"), again);
    assert_eq!(state(skipped), Said::Done);
    let words = ["unskip", "tick-a", "--reason", "It can be read again."];
    let done = way::send(&operator, &way::parse(&words).unwrap()).await;
    assert!(done.unwrap().text.starts_with("unskip tick-a: done"));
    bench.wait_run_id("hgraph", "tick-a").await;
    assert_eq!(bench.run("hgraph").await["id"], "tick-a");
    // `base` came with v3.
    let item = json!({ "repo": "hgraph", "head": "a".repeat(40), "tag": "0.9.41" });
    assert_eq!(state(ask("base", item, "base-1").await), Said::Refused);
}

#[test]
fn the_words_of_the_ways() {
    let parse = |words: &str| {
        command::parse(&Ctx {
            args: words.split_whitespace().map(str::to_owned).collect(),
            ..Ctx::default()
        })
    };
    let act = |action, version: Option<&str>, reason: Option<&str>, minutes| {
        Cmd::Act(command::Act {
            action,
            repo: "hgraph".into(),
            version: version.map(str::to_owned),
            reason: reason.map(str::to_owned),
            wait: Duration::minutes(minutes),
        })
    };
    // As `status` prints them.
    let again = parse("release again hgraph").unwrap();
    assert_eq!(again, act("again", None, None, 15));
    let ends = parse("release withdraw hgraph").unwrap();
    assert_eq!(ends, act("withdraw", None, None, 15));
    let ends = parse("release abandon hgraph 0.9.42 --reason late --wait 2m").unwrap();
    assert_eq!(ends, act("abandon", Some("0.9.42"), Some("late"), 2));
    assert_eq!(parse("release override").unwrap(), Cmd::Ways);
    let skip = parse("override skip m-1 --reason late --thread q-0123abcd --id r-1 --wait 1m");
    let body = json!({
        "way": "skip", "item": { "id": "m-1" }, "reason": "late", "thread": "q-0123abcd",
    });
    let order = Order {
        body,
        id: Some("r-1".into()),
        wait: Duration::minutes(1),
    };
    assert_eq!(skip.unwrap(), Cmd::Override(order));
    let head = "89abcdef".repeat(5);
    let base = parse(&format!(
        "override base hgraph {head} v0.9.41 --reason late"
    ));
    let order = Order {
        body: json!({
            "way": "base", "reason": "late",
            "item": { "repo": "hgraph", "head": head, "tag": "v0.9.41" },
        }),
        id: None,
        wait: Duration::minutes(15),
    };
    assert_eq!(base.unwrap(), Cmd::Override(order));
    for (bad, why) in [
        ("hgraph --reason late", "needs a repository"),
        (&*format!("a/b {head} v1 --reason late"), "not a repository"),
        ("hgraph 89abcdef v1 --reason late", "not a full commit"),
        (
            &*format!("hgraph {head} --reason late"),
            "a commit and a tag",
        ),
        (&*format!("hgraph {head} v1..^ --reason late"), "not a tag"),
        (&*format!("hgraph {head} v1"), "needs --reason"),
    ] {
        let refused = parse(&format!("override base {bad}"))
            .unwrap_err()
            .to_string();
        assert!(refused.contains(why), "{refused}");
    }
    let longest = u64::MAX.to_string();
    for row in ["4", &*longest, &*head] {
        let renew = parse(&format!(
            "override review-renew hgraph {row} --at 17 --reason late"
        ));
        let order = Order {
            body: json!({
                "way": "review-renew", "reason": "late",
                "item": { "repo": "hgraph", "row": row, "at": 17 },
            }),
            id: None,
            wait: Duration::minutes(5),
        };
        assert_eq!(renew.unwrap(), Cmd::Override(order));
    }
    let long = format!("hgraph 4 --at 17 --id {}", "a".repeat(101));
    for (bad, why) in [
        ("hgraph", "needs a repository and a row"),
        ("a/b 4 --at 17", "not a repository"),
        ("hgraph 0 --at 17", "is neither"),
        ("hgraph 18446744073709551616 --at 17", "is neither"),
        ("hgraph 89abcdef --at 17", "is neither"),
        ("hgraph 4", "needs --at"),
        ("hgraph 4 --at 0", "not a revision"),
        ("hgraph 4 --at none", "not a revision"),
        (&*long, "at most 100"),
    ] {
        let refused = parse(&format!("override review-renew {bad} --reason late"))
            .unwrap_err()
            .to_string();
        assert!(refused.contains(why), "{refused}");
    }
    assert!(parse("override publish hgraph 0123 --reason late").is_err());
    for step in [
        "tag",
        "question",
        "recheck",
        "workflow",
        "forge-tag",
        "check-",
    ] {
        assert!(parse(&format!("override settle hgraph {step} --reason late")).is_err());
    }
    for bad in [
        "again",
        "again a b",
        "again a --reason late",
        "withdraw a/b",
        "withdraw a --reason",
        "abandon a",
        "abandon a 1 2",
        "override skip",
        "override skip m-1",
        "override skip m-1 --reason",
        "override skip m-1 --reason late --reason late",
        "override skip m-1 --reason late --thread here",
        "override skip m-1 --reason late --wait 0s",
        "override drop m-1 --reason late",
        "override skip m-1 --at 17 --reason late",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn a_reader_refusal_can_still_be_ended_with_its_history() {
    let bench = stopped().await;
    let mut bad = bench.run("hgraph").await;
    bad["missing"] = json!(["a proof"]);
    bad["override"] = json!("publish-1");
    bad["proofs"] = json!([{"platform":"linux-x86_64","state":"passed"}]);
    spoil(&bench, RUN, bad).await;
    assert!(
        refuses(&bench, &asked("retry", Act::Again))
            .await
            .contains("cannot be read")
    );
    does(&bench, "end", Act::Withdraw).await;
    let ended = bench.run("hgraph").await;
    assert_eq!(ended["state"], "withdrawn");
    assert_eq!(ended["override"], "publish-1");
    assert_eq!(ended["missing"], json!(["a proof"]));
    assert!(ended.get("proofs").is_none());
}
