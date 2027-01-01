//! A build or a test run that never gives a result, and the coordinator's
//! `assign` to the worker that waits for it (hgl-ai#4213), on virtual time.
use super::*;
use crate::outage::Away;
use std::sync::Arc;

const BUILD: &str = "20261217-000000-aaaaaa";
const RUN: &str = "20261217-020000-000002";
/// The coordinator's new try at the same work.
const AGAIN: &str = "20261217-030000-000003";

/// Which work of the worker ended as not run.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Of {
    Run,
    Build,
    /// The release tests of a build that passed.
    Tests,
}

impl Of {
    fn unit(self) -> &'static str {
        if self == Of::Build {
            "builder"
        } else {
            "tester"
        }
    }

    fn doc(self, id: &str) -> String {
        match self {
            Of::Build => format!("doc.builder.build.{id}"),
            _ => format!("doc.tester.run.{id}"),
        }
    }
}

/// A bridge with a worker that waits for work whose one try was `status`.
/// Returns the id of that try.
async fn waits(w: &W, of: Of, status: &str) -> (Running, String) {
    let seat = json!(worker("impl"));
    let mut row = json!({"kind":"build","id":ASK,"task":{"repo":"demo","issue":12},
        "ref":BUILD,"purpose":"iterate","expected":"build","turn":"20261217T000000Z-gone"});
    let id = match of {
        Of::Run => {
            row["kind"] = json!("test");
            row["ref"] = json!(RUN);
            row["purpose"] = json!("custom");
            row["of_build"] = json!(BUILD);
            row["expected"] = json!("custom");
            let mut sent = row.clone();
            sent["request"] = json!({"about":{"repo":"demo","issue":12,"ask":ASK},
                "body":{"repo":"demo","id":RUN,"kind":"custom","build":BUILD,"steps":["unit"]}});
            direct_wrote(&w.h.p, &seat, &sent).await;
            RUN.to_owned()
        }
        Of::Build => {
            builder_wrote(&w.h.p, &seat, ASK, &row, "pass").await;
            BUILD.to_owned()
        }
        Of::Tests => {
            let mut note = replies::ready_pass(&w.h)["body"].clone();
            note["build"] = json!(BUILD);
            // The builder's clock is a little behind that of the asker.
            note["id"] = json!("20261216-235958-000002");
            tester_wrote(&w.h.p, &seat, ASK, &note).await;
            row["purpose"] = json!("ready");
            row["expected"] = json!("release");
            note["id"].as_str().unwrap().to_owned()
        }
    };
    end(w, of, &id, status).await;
    w.roles.answers(quiet());
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.amend(PLAYED_HOST, DOC, |d| d["asks"] = json!([row]))
        .await;
    (running, id)
}

async fn end(w: &W, of: Of, id: &str, status: &str) {
    let change = |r: &mut Value| r["status"] = json!(status);
    replies::amend(&w.h, of.unit(), &of.doc(id), change).await;
}

/// The assign ended the wait, once, and its turn ran with no match.
async fn assigned(w: &W, place: &Place, id: &str) {
    w.h.ack(place).await;
    let doc = w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    assert_eq!(doc["asks"], json!([]));
    // The turn wrote nothing and its start head is not proved on the forge, so it owes a
    // round end. The run alone for that, which has no note, can have begun by now.
    let mut runs = w.roles.runs();
    runs.retain(|r| r.get("notes").is_some());
    assert_eq!(notes_of(&runs), [json!(id)]);
    let run = &runs[0];
    assert!(run["notes"][0].get("matched").is_none(), "{run}");
}

#[tokio::test(start_paused = true)]
async fn an_assign_ends_the_wait_for_work_that_was_not_run() {
    for of in [Of::Run, Of::Build, Of::Tests] {
        for status in ["not-run", "stopped"] {
            let mut w = W::new().await;
            let (running, _) = waits(&w, of, status).await;
            w.beats(1).await;
            assert!(w.roles.runs().is_empty(), "{of:?} {status}");
            let place = w.assign("override").await;
            assigned(&w, &place, "override").await;
            running.stop().await.unwrap();
            w.check();
        }
    }
}

/// The builder owes the author the reason (hgl-ai#7373): the assign that came before its
/// note goes after it.
#[tokio::test(start_paused = true)]
async fn an_assign_goes_after_the_note_that_the_builder_owes() {
    let mut w = W::new().await;
    let (running, id) = waits(&w, Of::Build, "running").await;
    let assign = w.assign("override").await;
    replies::amend(&w.h, "builder", &Of::Build.doc(&id), |r| {
        r["status"] = json!("not-run");
        r["steps"] = json!([]);
        r["reason"] = json!("no place");
        r["note_owed"] = json!(true);
    })
    .await;
    w.beats(2).await;
    assert!(w.roles.runs().is_empty());
    assert_eq!(w.h.doc(DOC).await["asks"][0]["id"], ASK);

    let builder = w.h.p.connect(&w.h.p.identity("builder"));
    let record = builder.doc_get(&Of::Build.doc(&id)).await.unwrap().unwrap();
    let mut body = record.value;
    for key in ["asked", "note_owed"] {
        body.as_object_mut().unwrap().remove(key);
    }
    let about = kit::About {
        ask: Some(ASK.into()),
        head: body["head"].as_str().map(str::to_owned),
        ..demo()
    };
    let note = Draft::new("note.build", body).v(2).id("unrun").about(about);
    let place = builder.send_note_to(&worker("impl"), note).await.unwrap();
    w.h.ack(&place.place).await;
    w.h.ack(&assign).await;
    let mut runs = w.roles.runs();
    runs.retain(|r| r.get("notes").is_some());
    assert_eq!(notes_of(&runs), [json!("unrun"), json!("override")]);
    assert_eq!(runs[0]["notes"][0]["matched"]["id"], ASK);
    assert!(runs[1]["notes"][0].get("matched").is_none());
    assert_eq!(w.h.doc(DOC).await["asks"], json!([]));
    running.stop().await.unwrap();
    w.check();
}

/// As [`waits`] for a build, with a bridge whose lists and reads the test sees.
async fn waits_on(w: &W, status: &str) -> (Running, Away) {
    let (running, _) = waits(w, Of::Build, status).await;
    running.stop().await.unwrap();
    let plain = w.h.p.hub.connect(&format!("bridge.{}", w.h.opts.host));
    let hub = Away::over(Arc::new(plain), false);
    let (opts, now) = (w.h.opts.clone(), w.h.p.clock.now());
    let running = Bridge::start(Arc::new(hub.clone()), opts, now, None)
        .await
        .unwrap();
    hub.lists(1).await;
    w.beats(1).await;
    (running, hub)
}

/// The builder writes a record that is of no build.
async fn write(w: &W, n: usize) {
    let kind = "doc.builder.resources.v1";
    let (examples, _) = w.h.p.contracts.examples(kind).unwrap();
    let other = examples.into_iter().next().unwrap().value;
    let builder = w.h.p.connect(&w.h.p.identity("builder"));
    let name = format!("doc.builder.resources.other-{n}");
    builder.doc_create(&name, other).await.unwrap();
}

/// The note `id` is in the queue of the worker.
async fn queued(w: &W, id: &str) {
    w.h.p
        .hub
        .until(|hub| {
            let events = messages(hub, "evt.bridge.note");
            events.iter().any(|e| e.body["note"] == id)
        })
        .await;
}

/// The last look of the first assign asks for a list, which ends while the start of its
/// turn is withdrawn. The records are all known by then, and the second still waits.
#[tokio::test(start_paused = true)]
async fn a_later_assign_does_not_go_first_as_the_list_ends_in_a_withdrawal() {
    let mut w = W::new().await;
    let (running, hub) = waits_on(&w, "not-run").await;
    hub.lists_slowly();
    write(&w, 0).await;
    let first = w.assign("first").await;
    w.assign("second").await;
    hub.lists(1).await;
    queued(&w, "second").await;
    write(&w, 1).await;
    let put = format!("put:{DOC}");
    let (start, back) = (w.h.p.hub.gate(&put), w.h.p.hub.gate(&put));
    hub.let_go(1);
    start.reached().await;
    start.open();
    back.reached().await;
    assert!(w.h.doc(DOC).await.get("turn").is_some());
    hub.lists(2).await;
    hub.let_go(2);
    hub.listed(2).await;
    back.open();
    w.h.ack(&first).await;
    w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    let mut runs = w.roles.runs();
    runs.retain(|r| r.get("notes").is_some());
    assert_eq!(notes_of(&runs)[0], "first");
    // The turn of the second can be under way.
    running.stop().await.unwrap();
    w.h.check();
}

/// The queue of a worker has no limit. However many assigns wait behind work under way,
/// a beat reads the records of that work as often as for one.
#[tokio::test(start_paused = true)]
async fn many_assigns_behind_running_work_cost_the_reads_of_one() {
    let mut w = W::new().await;
    let (running, hub) = waits_on(&w, "running").await;
    w.assign("assign-0").await;
    w.beats(2).await;
    hub.reads();
    w.beats(4).await;
    let one = hub.reads();
    assert!(one > 0);
    for n in 1..30 {
        w.assign(&format!("assign-{n}")).await;
    }
    queued(&w, "assign-29").await;
    w.beats(2).await;
    hub.reads();
    w.beats(4).await;
    let many = hub.reads();
    // A beat can have a pass more or less, but not one for each note.
    assert!(
        many <= 3 * one,
        "{many} reads for 30 assigns, {one} for one"
    );
    assert!(w.roles.runs().is_empty());
    running.stop().await.unwrap();
    w.check();
}

/// The builder writes another record while each list of the builds is read, and a list
/// takes longer than an unused proof is kept. The judgment of the waits and the admission
/// share theirs, so one list serves the first look and one the last.
#[tokio::test(start_paused = true)]
async fn an_assign_goes_though_each_list_of_the_builds_takes_long() {
    let mut w = W::new().await;
    let (running, hub) = waits_on(&w, "not-run").await;
    hub.lists_slowly();
    write(&w, 0).await;
    let place = w.assign("override").await;
    for n in [1, 2] {
        hub.lists(n).await;
        write(&w, n).await;
        w.beats(2).await;
        assert!(w.roles.runs().is_empty(), "list {n}");
        hub.let_go(n);
    }
    tokio::select! {
        biased;
        () = w.h.ack(&place) => {}
        () = hub.lists(3) => panic!("the looks ask in turn"),
    }
    assigned(&w, &place, "override").await;
    running.stop().await.unwrap();
    w.check();
}

/// The live case: the assign came first, and the last try ended after it.
#[tokio::test(start_paused = true)]
async fn an_assign_waits_for_a_try_under_way_and_goes_at_its_end() {
    for of in [Of::Run, Of::Build, Of::Tests] {
        let mut w = W::new().await;
        let (running, first) = waits(&w, of, "not-run").await;
        let again = |r: &mut Value| r["status"] = json!("running");
        replies::copy(&w.h, of.unit(), &first, AGAIN, again).await;
        let place = w.assign("override").await;
        w.beats(2).await;
        assert!(w.roles.runs().is_empty(), "{of:?}");
        assert_eq!(w.h.doc(DOC).await["asks"][0]["id"], ASK);
        end(&w, of, AGAIN, "not-run").await;
        w.beats(1).await;
        assigned(&w, &place, "override").await;
        running.stop().await.unwrap();
        w.check();
    }
}

/// Roles lists the asks of the handoff as outstanding, so one with no reply to
/// come is no more in it.
#[tokio::test(start_paused = true)]
async fn the_turn_of_the_assign_is_told_of_no_ended_wait() {
    let mut w = W::new().await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    w.roles.answer(1, wrote(H1));
    w.roles.answers(quiet());
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    let seat = w
        .until(DOC, |d| d.get("turn").is_none() && d["handoff"].is_object())
        .await;
    running.stop().await.unwrap();
    let row = json!({"kind":"build","id":ASK,"ref":BUILD,"head":H1,"purpose":"iterate",
        "task":{"repo":"demo","issue":12},"expected":"build"});
    builder_wrote(&w.h.p, &seat["seat"], ASK, &row, "pass").await;
    end(&w, Of::Build, BUILD, "not-run").await;
    let listed = |r: &mut Value| r["role"]["asked"] = json!([ASK, "q-0123abcd"]);
    w.amend(PLAYED_HOST, HANDOFF, listed).await;
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let at = bridge.doc_get(HANDOFF).await.unwrap().unwrap().revision;
    w.amend(PLAYED_HOST, DOC, |d| {
        d["asks"] = json!([row, {"kind":"question","id":"q-0123abcd"}]);
        d["handoff"]["revision"] = json!(at.0);
    })
    .await;
    let running = w.start().await;
    let place = w.assign("override").await;
    w.h.ack(&place).await;
    let runs = w.roles.runs();
    let run = runs.last().unwrap();
    assert_eq!(run["notes"][0]["note"]["env"]["id"], "override");
    assert_eq!(
        run["handoff"]["record"]["role"]["asked"],
        json!(["q-0123abcd"])
    );
    assert_eq!(w.h.doc(DOC).await["asks"][0]["id"], "q-0123abcd");
    running.stop().await.unwrap();
    w.check();
}

/// Work with a result, or of no known end, keeps the note behind it.
#[tokio::test(start_paused = true)]
async fn an_assign_ends_no_wait_that_can_still_have_its_reply() {
    for (of, status) in [
        (Of::Run, "running"),
        (Of::Run, "fail"),
        (Of::Build, "queued"),
        (Of::Build, "pass"),
        (Of::Tests, "pass"),
    ] {
        let mut w = W::new().await;
        let (running, _) = waits(&w, of, status).await;
        w.assign("early").await;
        w.beats(2).await;
        assert!(w.roles.runs().is_empty(), "{of:?} {status}");
        assert_eq!(w.h.doc(DOC).await["asks"][0]["id"], ASK);
        running.stop().await.unwrap();
        w.check();
    }
}

/// The work passed, and a `fresh` replaced that result (hgl-ai#4635). The wait
/// stays until the attempt that takes over for this ask is there and has ended.
/// The records have the fields that the builder and the tester write.
#[tokio::test(start_paused = true)]
async fn an_assign_ends_the_wait_for_work_whose_result_was_replaced() {
    const OTHER: &str = "20261217-000000-00000a";
    /// A second try at the worker's work with the same result. The builder asks
    /// again only for the last of the two, which is BUILD.
    const TWIN: &str = "20261217-000000-00000c";
    /// Asked before the override, by a clock that is ahead of the override's.
    const BEFORE: &str = "20261217-030001-000001";
    /// What the builder's `answer_again` asks for BUILD after `override-1`.
    const ANSWER: &str = "20261217-030000-ffeb22";
    /// Runs asked for by hand after the override, in its second and by a clock
    /// that is behind.
    const SAME: &str = "20261217-030000-000004";
    const BEHIND: &str = "20261217-025900-000005";
    // Whether the worker's work reused the other asker's or the reverse, whether
    // the `fresh` is of the worker's own work, whether a second try had the same
    // result, and the attempt that takes over.
    for (of, reused, own, twin, next) in [
        (Of::Build, true, true, false, AGAIN),
        (Of::Build, true, false, false, ANSWER),
        (Of::Build, true, false, true, ANSWER),
        (Of::Build, false, false, false, ANSWER),
        (Of::Build, false, false, true, ANSWER),
        (Of::Tests, true, true, false, AGAIN),
        (Of::Tests, true, false, false, SAME),
        (Of::Tests, true, false, true, SAME),
        (Of::Tests, true, false, false, BEHIND),
        (Of::Tests, false, false, false, SAME),
        (Of::Tests, false, false, false, BEHIND),
    ] {
        let case = format!("{of:?}, reused {reused}, own {own}, twin {twin}, {next}");
        let mut w = W::new().await;
        let (running, first) = waits(&w, of, "pass").await;
        let unit = of.unit();
        let others = |r: &mut Value| {
            if of == Of::Build {
                r["asked"]["request"]["env"]["id"] = json!("ask-other");
                r["asked"]["request"]["body"]["id"] = json!(OTHER);
            } else {
                r["asked"]["event"]["ask"] = json!("ask-other");
            }
        };
        // An earlier try, which was stopped, is not the one that takes over.
        let stopped = |r: &mut Value| r["status"] = json!("stopped");
        replies::copy(&w.h, unit, &first, BEFORE, stopped).await;
        replies::copy(&w.h, unit, &first, OTHER, others).await;
        if of == Of::Tests {
            let retry = |r: &mut Value| r["retry_of"] = json!(BEFORE);
            replies::amend(&w.h, unit, &of.doc(&first), retry).await;
        }
        let (alias, source) = if reused {
            (first.as_str(), OTHER)
        } else {
            (OTHER, first.as_str())
        };
        let reuses = |r: &mut Value| {
            r["reused"] = json!({"from":source,"host":"build-a","how":"pass"});
        };
        replies::amend(&w.h, unit, &of.doc(alias), reuses).await;
        if twin {
            replies::copy(&w.h, unit, &first, TWIN, reuses).await;
        }
        let place = w.assign("override").await;
        w.beats(2).await;
        assert!(w.roles.runs().is_empty(), "in force: {case}");
        replies::amend(&w.h, unit, &of.doc(source), |r| {
            r["replaced"] = json!({"by":AGAIN,"override":"override-1"});
        })
        .await;
        w.beats(2).await;
        assert!(w.roles.runs().is_empty(), "nothing written: {case}");
        let fresh = |r: &mut Value| {
            for key in ["reused", "replaced", "retry_of"] {
                r.as_object_mut().unwrap().remove(key);
            }
            r["status"] = json!("running");
        };
        if !own {
            // The other asker's new work has ended. No reply to the worker is of it.
            replies::copy(&w.h, unit, OTHER, AGAIN, |r| {
                fresh(r);
                r["status"] = json!("stopped");
            })
            .await;
            w.beats(2).await;
            assert!(w.roles.runs().is_empty(), "no answer yet: {case}");
        }
        replies::copy(&w.h, unit, &first, next, |r| {
            fresh(r);
            if of == Of::Tests && !own {
                r["retry_of"] = json!(first);
            }
        })
        .await;
        w.beats(2).await;
        assert!(w.roles.runs().is_empty(), "under way: {case}");
        assert_eq!(w.h.doc(DOC).await["asks"][0]["id"], ASK);
        end(&w, of, next, "stopped").await;
        w.beats(1).await;
        assigned(&w, &place, "override").await;
        running.stop().await.unwrap();
        w.check();
    }
}
