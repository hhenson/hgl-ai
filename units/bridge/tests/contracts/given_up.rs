//! A build or a test run that never gives a result, and the coordinator's
//! `assign` to the worker that waits for it (hgl-ai#4213), on virtual time.
use super::*;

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
    let runs = w.roles.runs();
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

/// The build passed with the result of another asker's build, which a `fresh`
/// then replaced: that pass is no result any more (hgl-ai#4635). The wait stays
/// until the attempt that takes over is there and has ended. That one is the
/// `fresh` build itself, or is asked after a `fresh` for the other asker.
#[tokio::test(start_paused = true)]
async fn an_assign_ends_the_wait_for_a_reused_build_that_was_replaced() {
    const SOURCE: &str = "20261217-000000-00000a";
    const BEFORE: &str = "20261217-000000-00000b";
    for by in [AGAIN, "20261217-030000-000004"] {
        let mut w = W::new().await;
        let (running, alias) = waits(&w, Of::Build, "pass").await;
        // An earlier try, which was stopped, is not the one that takes over.
        let stopped = |r: &mut Value| r["status"] = json!("stopped");
        replies::copy(&w.h, "builder", &alias, BEFORE, stopped).await;
        replies::copy(&w.h, "builder", &alias, SOURCE, |r| {
            r["asked"]["request"]["env"]["id"] = json!("ask-other");
            r["asked"]["request"]["body"]["id"] = json!(SOURCE);
        })
        .await;
        replies::amend(&w.h, "builder", &Of::Build.doc(&alias), |r| {
            r["reused"] = json!({"from":SOURCE,"host":"build-a","how":"pass"});
        })
        .await;
        let place = w.assign("override").await;
        w.beats(2).await;
        assert!(w.roles.runs().is_empty(), "in force, {by}");
        replies::amend(&w.h, "builder", &Of::Build.doc(SOURCE), |r| {
            r["replaced"] = json!({"by":by,"override":"override-1"});
        })
        .await;
        w.beats(2).await;
        assert!(w.roles.runs().is_empty(), "not written yet, {by}");
        replies::copy(&w.h, "builder", &alias, AGAIN, |r| {
            r.as_object_mut().unwrap().remove("reused");
            r["status"] = json!("running");
        })
        .await;
        w.beats(2).await;
        assert!(w.roles.runs().is_empty(), "under way, {by}");
        assert_eq!(w.h.doc(DOC).await["asks"][0]["id"], ASK);
        end(&w, Of::Build, AGAIN, "stopped").await;
        w.beats(1).await;
        assigned(&w, &place, "override").await;
        running.stop().await.unwrap();
        w.check();
    }
}
