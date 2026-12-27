//! A lander status that an `unskip` gives again after EVT was deleted and made
//! again (#6079). Its old place says nothing against the places of today's EVT.
use super::*;
use hgl_ai_kit::Clock;

pub(crate) fn remake(p: &Player) {
    p.clock.advance(chrono::Duration::seconds(1));
    p.hub.remake_stream("EVT");
}

/// What a set-aside keeps of this message: its place and when the hub took it.
pub(crate) fn kept(p: &Player, mut m: Message) -> Message {
    m.place = m.place.with_accepted_at(p.clock.now());
    m
}

async fn land(ctx: &Ctx) -> Value {
    standing(ctx).await["routing"]["land"].clone()
}

fn told(p: &Player) -> Vec<String> {
    let said = decisions(p, "escalate").into_iter();
    said.map(|m| m.body["reason"].as_str().unwrap().to_owned())
        .collect()
}

/// How the old status comes to the coordinator.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Old {
    /// Set aside, and given again after EVT was remade.
    Restored,
    /// The same, by a kit that kept no acceptance time.
    Undated,
    /// Taken in before EVT was remade.
    Saved,
    /// The same, by a version that did not save which EVT a place is of.
    Unmarked,
}
const OLD: [Old; 4] = [Old::Restored, Old::Undated, Old::Saved, Old::Unmarked];

/// Leave the coordinator's rows as an earlier version saved them.
pub(crate) async fn unmark(ctx: &Ctx) {
    const ADDED: [&str; 15] = [
        "states_in",
        "files_in",
        "followed_from_in",
        "told_findings",
        "stated_in",
        "main_in",
        "origin",
        "origins",
        "asked_in",
        "repeated_in",
        "finding_places",
        "ready_origin",
        "visit_origin",
        "trigger_origin",
        "objection_origin",
    ];
    fn strip(v: &mut Value) {
        match v {
            Value::Object(o) => {
                for key in ADDED {
                    o.remove(key);
                }
                o.values_mut().for_each(strip);
            }
            Value::Array(a) => a.iter_mut().for_each(strip),
            _ => (),
        }
    }
    for key in [
        "doc.coordinator.pool",
        "doc.coordinator.pull.demo.40",
        "doc.coordinator.pull.demo.41",
    ] {
        if let Some(mut doc) = ctx.hub.doc_get(key).await.unwrap() {
            strip(&mut doc.value);
            let saved = ctx.hub.doc_update(key, doc.value, doc.revision).await;
            saved.unwrap();
        }
    }
}

/// Remake EVT, with `fresh` and then the old message after it. Each delivery
/// is handled by a new process.
async fn across(p: &Player, ctx: &Ctx, way: Old, old: Message, fresh: &Message) {
    let old = kept(p, old);
    if matches!(way, Old::Saved | Old::Unmarked) {
        give(ctx, &old).await;
    }
    if way == Old::Unmarked {
        unmark(ctx).await;
    }
    remake(p);
    give(ctx, fresh).await;
    let old = match way {
        Old::Undated => train::legacy_aside(ctx, &old).await,
        _ => old,
    };
    give(ctx, &old).await;
}

#[tokio::test]
async fn a_missing_receipt_counts_after_a_restored_status() {
    // The receipt is below the fresh places, or above them.
    for (way, at) in OLD.into_iter().flat_map(|way| [(way, 41), (way, 81)]) {
        let (mut p, unit, ctx, _a) = queued_at(carries, at).await;
        let holds = |seq| re(&p, stands(seq, LATER, "holds"));
        let request = asked(&p)[0].env.id.clone();
        let fresh = holds(52);
        across(&p, &ctx, way, holds(91), &fresh).await;
        let step = land(&ctx).await;
        assert_eq!(step["status"], json!([52, null]), "{way:?}");
        assert_eq!(asks(&p).len(), 1, "{way:?}");

        let missing = names(stands(53, LATER, "missing"), &request);
        give(&ctx, &missing).await;
        let step = land(&ctx).await;
        assert_eq!(
            (&step["state"], &step["request"], &step["denied_at"]),
            (&json!("Queued"), &json!(request), &json!(53)),
            "{way:?}"
        );
        assert_eq!(step["missing"], 53, "{way:?}");
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2), "{way:?}");

        // In one EVT a copy and an older status change nothing.
        for m in [&missing, &fresh] {
            give(&ctx, m).await;
            let step = land(&ctx).await;
            assert_eq!(step["status"], json!([53, null]), "{way:?}");
            assert_eq!(step["denied_at"], 53, "{way:?}");
            assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2), "{way:?}");
        }
        // A newer one does.
        let last = names(stands(54, LATER, "holds"), &request);
        give(&ctx, &last).await;
        assert_eq!(land(&ctx).await["denied_at"], 0, "{way:?}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_restored_answer_does_not_take_a_fresh_review_back() {
    for way in [Old::Restored, Old::Undated] {
        for refused in [false, true] {
            let (mut p, unit, ctx, _a) = queued(carries).await;
            let old = if refused {
                refusal(91, "review", "BLOCKED", true)
            } else {
                stands(91, LATER, "missing")
            };
            let fresh = re(&p, stands(52, LATER, "holds"));
            across(&p, &ctx, way, re(&p, old), &fresh).await;
            let step = land(&ctx).await;
            assert_eq!(
                (&step["state"], &step["status"], &step["denied_at"]),
                (&json!("Queued"), &json!([52, null]), &json!(0)),
                "{way:?} {refused}"
            );
            assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1), "{way:?}");
            keeps_contracts(&mut p, &unit);
        }
    }
}

#[tokio::test]
async fn a_saved_refusal_of_the_review_does_not_mask_a_fresh_status() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    give(&ctx, &re(&p, refusal(91, "review", "BLOCKED", true))).await;
    assert_eq!(land(&ctx).await["denied_at"], 91);
    remake(&p);
    give(&ctx, &re(&p, stands(52, LATER, "holds"))).await;
    let step = land(&ctx).await;
    assert_eq!(
        (&step["status"], &step["denied_at"]),
        (&json!([52, null]), &json!(0))
    );
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_entry_adopted_later_has_the_missing_receipt_of_todays_evt() {
    for way in OLD {
        let (mut p, unit, ctx, _a) = console_asked().await;
        let said = |seq, receipt: &str| names(stands(seq, MAIN, receipt), "console-ask");
        across(&p, &ctx, way, said(91, "holds"), &said(52, "holds")).await;
        let mut missing = said(53, "missing");
        missing.body["review"] = json!({"wrote":["independent"]});
        // An older one of the same EVT comes last.
        for m in [&missing, &missing, &said(52, "holds")] {
            give(&ctx, m).await;
        }
        assert_eq!((asked(&p).len(), asks(&p).len()), (0, 1), "{way:?}");
        // The signoff lets the step stand in that entry.
        give(&ctx, &arch(54, HEAD)).await;
        let step = land(&ctx).await;
        assert_eq!(
            (&step["entry"], &step["denied_at"]),
            (&json!("console-ask"), &json!(53)),
            "{way:?}"
        );
        assert_eq!((asked(&p).len(), asks(&p).len()), (0, 2), "{way:?}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_status_kept_before_the_prs_task_is_proved_is_of_todays_evt() {
    for way in OLD {
        let mut wrote = writer(3);
        wrote.body["family"] = json!("gpt");
        let (mut p, unit, ctx) = setup_unopened(14, true, Some(MAIN), Some(wrote)).await;
        revise(&p, "rules", "doc.rules.rules", carries).await;
        let _a = p.answer_requests(&unit).await;
        entries::lists(&p, "console-ask").await;
        let said = |seq, receipt: &str| names(stands(seq, MAIN, receipt), "console-ask");
        across(&p, &ctx, way, said(91, "holds"), &said(52, "holds")).await;
        for m in [said(53, "missing"), said(52, "holds")] {
            give(&ctx, &m).await;
        }
        for m in [
            pr(54, "opened-with-files", HEAD, Some(12)),
            pr(55, "read", HEAD, Some(12)),
            ready(56, HEAD, Some(40)),
        ] {
            give(&ctx, &m).await;
        }
        give(&ctx, &receipt(&asks(&p)[0], 57, NEON, "clean")).await;
        let step = land(&ctx).await;
        assert_eq!(
            (&step["entry"], &step["status"], &step["denied_at"]),
            (&json!("console-ask"), &json!([53, null]), &json!(53)),
            "{way:?}"
        );
        assert_eq!(asked(&p).len(), 0, "{way:?}");
        assert!(told(&p).is_empty(), "{way:?}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_status_that_an_earlier_version_saved_still_counts_in_its_own_evt() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    let mut late = re(&p, stands(42, LATER, "missing"));
    let mut last = re(&p, stands(43, LATER, "holds"));
    inject(&p, &mut late);
    inject(&p, &mut last);
    assert!(late.place < last.place);
    give(&ctx, &last).await;
    unmark(&ctx).await;
    give(&ctx, &late).await;
    let step = land(&ctx).await;
    assert_eq!(
        (&step["status"], &step["denied_at"]),
        (&json!([last.place.seq, null]), &json!(0))
    );
    assert_eq!(asks(&p).len(), 1);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_undated_status_does_not_replace_a_dated_one_after_two_recreations() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    let request = asked(&p)[0].env.id.clone();
    let first = kept(&p, re(&p, stands(91, MAIN, "holds")));
    remake(&p);
    let second = kept(&p, re(&p, stands(53, MAIN, "missing")));
    remake(&p);
    give(&ctx, &second).await;
    give(&ctx, &train::legacy_aside(&ctx, &first).await).await;
    let row = standing(&ctx).await;
    let step = &row["routing"]["land"];
    assert_eq!(
        (&step["status"], &step["denied_at"]),
        (&json!([53, null]), &json!(53))
    );
    assert_eq!(row["refusals"]["heard"][&request]["seq"], 53);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_review_of_todays_evt_answers_a_higher_old_denial() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    give(&ctx, &re(&p, stands(91, LATER, "missing"))).await;
    assert_eq!(asks(&p).len(), 2);
    remake(&p);
    // Its checkout had another `main`, so it counts by a carry alone.
    give(&ctx, &receipt(&asks(&p)[1], 54, NEON, "clean")).await;
    let row = standing(&ctx).await;
    assert_eq!(row["routing"]["land"]["denied_at"], 91);
    assert!(row["routing"]["review"].is_null());
    assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_signoff_counts_against_the_landers_word_of_its_own_evt() {
    let notes = |p: &Player| all(p, "note.signoff").len();
    let said = |seq, signoff| names(entries::signs(seq, signoff), "console-ask");
    let again = |seq| {
        let mut m = arch(seq, HEAD);
        m.env.id = "signed-again".into();
        m.body["evidence"] = json!("Read again at this head.");
        m
    };
    // The old signoff is above the fresh word, also at the place of the next
    // signoff, or the old word is above the fresh signoff.
    for (first, high) in [(81, true), (55, true), (45, false)] {
        let (mut p, unit, ctx, _a) = console_asked().await;
        give(&ctx, &arch(first, HEAD)).await;
        assert_eq!(notes(&p), 1, "{high}");
        if high {
            remake(&p);
            give(&ctx, &said(52, "missing")).await;
        } else {
            give(&ctx, &said(91, "missing")).await;
            remake(&p);
        }
        assert_eq!((notes(&p), told(&p).len()), (2, 0), "{high}");
        assert!(!standing(&ctx).await["routing"]["signoff"].is_null());
        // A copy of the old signoff is no new one.
        let mut copy = arch(54, HEAD);
        copy.env.id = "copied".into();
        give(&ctx, &copy).await;
        assert!(!standing(&ctx).await["routing"]["signoff"].is_null());
        assert_eq!((notes(&p), told(&p).len()), (2, 0), "{high}");
        give(&ctx, &again(55)).await;
        assert!(standing(&ctx).await["routing"]["signoff"].is_null());
        assert_eq!((notes(&p), told(&p).len()), (2, 0), "{high}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_late_or_repeated_refusal_does_not_take_a_newer_status_back() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    let refused = |seq| re(&p, refusal(seq, "review", "BLOCKED", true));
    let (late, next) = (refused(51), refused(53));
    let holds = [52, 54].map(|seq| re(&p, stands(seq, LATER, "holds")));
    for (m, at, denied) in [
        (&holds[0], 52, 0),
        (&late, 52, 0),
        (&next, 53, 53),
        (&next, 53, 53),
        (&holds[1], 54, 0),
        (&next, 54, 0),
        (&late, 54, 0),
    ] {
        give(&ctx, m).await;
        let step = land(&ctx).await;
        assert_eq!(
            (&step["status"], &step["denied_at"]),
            (&json!([at, null]), &json!(denied)),
            "{} after {at}",
            m.place.seq
        );
    }
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn another_answer_at_the_place_of_an_unmarked_one_counts() {
    // The step holds the old status, or takes it up with its entry later.
    for adopted in [false, true] {
        let (mut p, unit, ctx, _a) = if adopted {
            console_asked().await
        } else {
            queued(carries).await
        };
        let main = if adopted { MAIN } else { LATER };
        let said = |receipt: &str| {
            let m = stands(91, main, receipt);
            if adopted {
                names(m, "console-ask")
            } else {
                re(&p, m)
            }
        };
        give(&ctx, &said("holds")).await;
        unmark(&ctx).await;
        let mut missing = said("missing");
        missing.env.id = "fresh-missing".into();
        if adopted {
            missing.body["review"] = json!({"wrote":["independent"]});
        }
        remake(&p);
        upgrade(&p, 89);
        inject(&p, &mut missing);
        assert_eq!(missing.place.seq, 91);
        // Another event loads the row first.
        give(&ctx, &changed(60)).await;
        give(&ctx, &missing).await;
        if adopted {
            assert_eq!(asks(&p).len(), 1);
            give(&ctx, &arch(92, HEAD)).await;
        }
        let step = land(&ctx).await;
        assert_eq!(
            (&step["status"], &step["denied_at"], &step["missing"]),
            (&json!([91, null]), &json!(91), &json!(91)),
            "{adopted}"
        );
        assert_eq!(asks(&p).len(), 2, "{adopted}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_copied_review_is_as_old_as_its_original() {
    let (mut p, unit, ctx, _a) = queued_at(carries, 81).await;
    remake(&p);
    give(&ctx, &re(&p, stands(53, LATER, "missing"))).await;
    assert_eq!(asks(&p).len(), 2);
    let mut copy = receipt(&asks(&p)[0], 54, NEON, "clean");
    copy.env.id = "copied".into();
    give(&ctx, &copy).await;
    assert!(!standing(&ctx).await["routing"]["review"].is_null());
    // The new review comes at the place that the old one had.
    let mut fresh = receipt(&asks(&p)[1], 81, NEON, "clean");
    fresh.env.id = "fresh".into();
    give(&ctx, &fresh).await;
    let row = standing(&ctx).await;
    assert!(row["routing"]["review"].is_null());
    assert_eq!(row["proofs"]["conflict"], false);
    assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_signoff_found_in_the_history_counts_at_once() {
    let (mut p, unit, ctx, _a) = console_asked().await;
    give(&ctx, &arch(45, HEAD)).await;
    let missing = names(entries::signs(91, "missing"), "console-ask");
    give(&ctx, &missing).await;
    assert!(!standing(&ctx).await["routing"]["signoff"].is_null());
    remake(&p);
    upgrade(&p, 52);
    let mut signed = arch(0, HEAD);
    signed.env.id = "signed-again".into();
    signed.body["evidence"] = json!("Read again at this head.");
    inject(&p, &mut signed);
    // Another bridge's answer needs the history that holds the signoff.
    let mut answer = receipt(&asks(&p)[0], 0, NEON, "clean");
    answer.env.id = "answered-again".into();
    answer.body["evidence"] = json!("Another reading");
    inject(&p, &mut answer);
    let d = originals::revoke("bridge.host-b", signed.place.seq);
    assert_eq!(d.handle(&ctx, &answer).await, Handled::Done);
    let row = standing(&ctx).await;
    assert!(row["proofs"]["seen"]["signed-again"]["origin"]["created"].is_string());
    assert!(row["routing"]["signoff"].is_null());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_older_ready_that_comes_late_hides_no_disagreement() {
    let (mut p, unit, ctx, _a) = queued_at(|_| (), 81).await;
    for seq in [80, 70] {
        give(&ctx, &ready(seq, HEAD, Some(40))).await;
    }
    assert_eq!((asked(&p).len(), told(&p).len()), (1, 0));
    remake(&p);
    give(&ctx, &re(&p, stands(53, MAIN, "missing"))).await;
    let said = told(&p);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("the lander finds no review"), "{said:?}");
    keeps_contracts(&mut p, &unit);
}

/// Leave out the whole statuses, which a still older version did not save.
async fn unheard(p: &Player) {
    revise(p, "coordinator", "doc.coordinator.pool", |v| {
        let said = v["row"]["refusals"].as_object_mut().unwrap();
        assert!(said.remove("heard").is_some());
    })
    .await;
}

/// The lander did not come to judge the review, nor the signoff.
fn blocked(seq: u64) -> Message {
    let mut m = stands(seq, LATER, "missing");
    let lines = m.body["lines"].as_array_mut().unwrap();
    for line in lines {
        if line["name"] == "pull request" || line["name"] == "sign-off" {
            line["status"] = json!("missing");
        }
    }
    m
}

#[tokio::test]
async fn a_status_without_a_review_is_not_taken_for_an_unmarked_one_that_holds() {
    // An older row does not have the whole status, but only the step.
    for whole in [true, false] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        give(&ctx, &re(&p, stands(91, LATER, "holds"))).await;
        unmark(&ctx).await;
        if !whole {
            unheard(&p).await;
        }
        let mut missing = re(&p, stands(53, LATER, "missing"));
        let mut last = re(&p, blocked(91));
        last.env.id = "fresh-blocked".into();
        remake(&p);
        upgrade(&p, 51);
        inject(&p, &mut missing);
        upgrade(&p, 89);
        inject(&p, &mut last);
        assert_eq!((missing.place.seq, last.place.seq), (53, 91));
        for (m, at) in [(&missing, 53), (&last, 91)] {
            give(&ctx, m).await;
            let step = land(&ctx).await;
            assert_eq!(
                (&step["status"], &step["denied_at"]),
                (&json!([at, null]), &json!(53)),
                "{whole}"
            );
            assert_eq!(asks(&p).len(), 2, "{whole}");
        }
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_answer_to_another_request_does_not_date_an_unmarked_denial() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    give(&ctx, &re(&p, stands(91, LATER, "missing"))).await;
    assert_eq!(asks(&p).len(), 2);
    unmark(&ctx).await;
    remake(&p);
    upgrade(&p, 89);
    let mut other = names(stands(91, LATER, "missing"), "other-ask");
    other.env.id = "other-missing".into();
    inject(&p, &mut other);
    assert_eq!(other.place.seq, 91);
    give(&ctx, &receipt(&asks(&p)[1], 54, NEON, "clean")).await;
    let row = standing(&ctx).await;
    assert_eq!(row["routing"]["land"]["denied_at"], 91);
    assert!(row["routing"]["review"].is_null());
    assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_answer_to_another_request_does_not_date_an_unmarked_signoff_cutoff() {
    let (mut p, unit, ctx, _a) = console_asked().await;
    give(&ctx, &arch(45, HEAD)).await;
    give(&ctx, &names(entries::signs(91, "missing"), "console-ask")).await;
    assert!(!standing(&ctx).await["routing"]["signoff"].is_null());
    unmark(&ctx).await;
    remake(&p);
    upgrade(&p, 89);
    let mut other = names(entries::signs(91, "missing"), "other-ask");
    other.env.id = "other-missing".into();
    inject(&p, &mut other);
    assert_eq!(other.place.seq, 91);
    let mut signed = arch(55, HEAD);
    signed.env.id = "signed-again".into();
    signed.body["evidence"] = json!("Read again at this head.");
    give(&ctx, &signed).await;
    assert!(standing(&ctx).await["routing"]["signoff"].is_null());
    assert_eq!(told(&p).len(), 0);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn another_ready_at_the_place_of_the_selected_one_hides_no_disagreement() {
    // It names another PR, or it is the same claim and was not taken in yet.
    for foreign in [true, false] {
        let (mut p, unit, ctx, _a) = queued_at(|_| (), 81).await;
        give(&ctx, &ready(80, HEAD, Some(40))).await;
        if !foreign {
            unmark(&ctx).await;
        }
        remake(&p);
        let mut other = ready(80, HEAD, Some(if foreign { 41 } else { 40 }));
        other.env.id = "other-ready".into();
        if foreign {
            let done = lands().handle(&ctx, &other).await;
            assert!(matches!(done, Handled::Refused(_)), "{done:?}");
        } else {
            upgrade(&p, 78);
            inject(&p, &mut other);
            assert_eq!(other.place.seq, 80);
        }
        give(&ctx, &re(&p, stands(53, MAIN, "missing"))).await;
        let said = told(&p);
        assert_eq!(said.len(), 1, "{foreign} {said:?}");
        assert!(said[0].contains("the lander finds no review"), "{said:?}");
        keeps_contracts(&mut p, &unit);
    }
}

/// A finding whose stamp is not proved. It earns no credit for a stage.
fn found(p: &Player, seq: u64) -> Message {
    let mut m = receipt(&asks(p)[0], seq, NEON, "findings");
    m.env.id = format!("found-{seq}");
    m.body["reviewer"]["role"] = json!("review-other");
    m.body["evidence"] = json!(format!("P2 found at {seq}"));
    m
}

#[tokio::test]
async fn a_finding_of_todays_evt_does_not_reopen_the_landing_for_an_old_review() {
    let (mut p, unit, ctx, m) = setup_route(14, true, false).await;
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let clean = receipt(&asks(&p)[0], 70, NEON, "clean");
    give(&ctx, &found(&p, 80)).await;
    give(&ctx, &clean).await;
    assert!(asked(&p).is_empty());
    remake(&p);
    give(&ctx, &found(&p, 53)).await;
    let row = standing(&ctx).await;
    assert_eq!(row["proofs"]["seen"].as_object().unwrap().len(), 3);
    assert!(asked(&p).is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_old_review_does_not_answer_a_finding_of_todays_evt() {
    let (mut p, unit, ctx, _a) = queued_at(|_| (), 70).await;
    assert!(standing(&ctx).await["routing"]["review"].is_null());
    remake(&p);
    give(&ctx, &found(&p, 53)).await;
    assert!(!standing(&ctx).await["routing"]["review"].is_null());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_unmarked_denial_stands_in_its_own_evt_if_the_rest_was_not_judged() {
    // The denial's own status did not judge the signoff, or a later status
    // judged neither.
    for later in [false, true] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        upgrade(&p, 60);
        let mut late = re(&p, stands(0, LATER, "holds"));
        let mut missing = re(&p, stands(0, LATER, "missing"));
        let lines = missing.body["lines"].as_array_mut().unwrap();
        let line = lines.iter_mut().find(|l| l["name"] == "sign-off");
        line.unwrap()["status"] = json!("missing");
        let mut last = re(&p, blocked(0));
        for (m, id) in [
            (&mut late, "late-holds"),
            (&mut missing, "missing"),
            (&mut last, "blocked"),
        ] {
            m.env.id = id.into();
            inject(&p, m);
        }
        assert!(late.place < missing.place && missing.place < last.place);
        give(&ctx, &missing).await;
        if later {
            give(&ctx, &last).await;
        }
        assert_eq!(asks(&p).len(), 2, "{later}");
        unmark(&ctx).await;
        unheard(&p).await;
        give(&ctx, &late).await;
        let step = land(&ctx).await;
        let denied = missing.place.seq;
        let newest = if later { last.place.seq } else { denied };
        assert_eq!(
            (&step["status"], &step["denied_at"]),
            (&json!([newest, null]), &json!(denied)),
            "{later}"
        );
        if !later {
            assert_eq!(step["missing"], denied);
        }
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2), "{later}");
        assert!(!standing(&ctx).await["routing"]["review"].is_null());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_unmarked_word_against_the_signoff_stands_in_its_own_evt() {
    let (mut p, unit, ctx, _a) = console_asked().await;
    give(&ctx, &arch(45, HEAD)).await;
    upgrade(&p, 60);
    let ours = |m| names(m, "console-ask");
    let mut late = ours(entries::signs(0, "holds"));
    let mut unsigned = ours(entries::signs(0, "missing"));
    let mut last = ours(blocked(0));
    for (m, id) in [
        (&mut late, "late-holds"),
        (&mut unsigned, "unsigned"),
        (&mut last, "blocked"),
    ] {
        m.env.id = id.into();
        inject(&p, m);
    }
    assert!(late.place < unsigned.place && unsigned.place < last.place);
    give(&ctx, &unsigned).await;
    give(&ctx, &last).await;
    let notes = |p: &Player| all(p, "note.signoff").len();
    assert_eq!(notes(&p), 2);
    unmark(&ctx).await;
    unheard(&p).await;
    give(&ctx, &late).await;
    let row = standing(&ctx).await;
    let (step, after) = (&row["routing"]["land"], unsigned.place.seq);
    assert_eq!(
        (&step["status"], &step["signoff_after"]),
        (&json!([last.place.seq, null]), &json!(after))
    );
    // The old signoff does not count again, and the fresh request stands.
    assert!(!row["routing"]["signoff"].is_null());
    assert_eq!((notes(&p), told(&p).len()), (2, 0));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_signoff_of_an_earlier_evt_is_asked_for_again_once_the_lander_misses_it() {
    let notes = |p: &Player| all(p, "note.signoff").len();
    let missing = |seq| names(entries::signs(seq, "missing"), "console-ask");
    let again = |seq| {
        let mut m = arch(seq, HEAD);
        m.env.id = format!("signed-{seq}");
        m.body["evidence"] = json!(format!("Read again at {seq}."));
        m
    };
    let (mut p, unit, ctx, _a) = console_asked().await;
    for m in [arch(45, HEAD), missing(47), again(81)] {
        give(&ctx, &m).await;
    }
    assert!(standing(&ctx).await["routing"]["signoff"].is_null());
    assert_eq!((notes(&p), told(&p).len()), (2, 0));
    remake(&p);
    give(&ctx, &missing(52)).await;
    let row = standing(&ctx).await;
    assert_eq!(row["routing"]["land"]["signoff_after"], 52);
    assert!(!row["routing"]["signoff"].is_null());
    assert_eq!((notes(&p), told(&p).len()), (3, 0));
    give(&ctx, &again(54)).await;
    assert!(standing(&ctx).await["routing"]["signoff"].is_null());
    // Within this EVT no other is asked for.
    give(&ctx, &missing(56)).await;
    assert_eq!(land(&ctx).await["signoff_after"], 52);
    assert_eq!((notes(&p), told(&p).len()), (3, 1));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_status_at_the_place_of_an_unmarked_denial_still_counts_when_it_comes() {
    for (whole, broken) in [(true, true), (false, true), (true, false), (false, false)] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        give(&ctx, &re(&p, stands(60, LATER, "missing"))).await;
        if broken {
            let mut breaks = re(&p, stands(91, LATER, "missing"));
            breaks.body["review"] = json!({"breaks_at":NEXT});
            give(&ctx, &breaks).await;
            assert_eq!(land(&ctx).await["status"], json!([91, NEXT]));
        }
        unmark(&ctx).await;
        if !whole {
            unheard(&p).await;
        }
        remake(&p);
        upgrade(&p, 58);
        let mut wrote = re(&p, stands(60, LATER, "missing"));
        wrote.env.id = "fresh-wrote".into();
        wrote.body["review"] = json!({"wrote":["independent"]});
        inject(&p, &mut wrote);
        assert_eq!(wrote.place.seq, 60);
        give(&ctx, &wrote).await;
        let step = land(&ctx).await;
        assert_eq!(
            (&step["status"], &step["denied_at"], &step["missing"]),
            (&json!([60, null]), &json!(60), &json!(60)),
            "{whole} {broken}"
        );
        assert_eq!(step["wrote"], json!(["independent"]), "{whole} {broken}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn two_proofs_at_one_place_of_evts_that_have_gone_are_no_conflict() {
    let (mut p, unit, ctx, _a) = queued_at(carries, 81).await;
    let mut other = arch(81, HEAD);
    other.env.id = "other-evt".into();
    unmark(&ctx).await;
    remake(&p);
    give(&ctx, &train::legacy_aside(&ctx, &other).await).await;
    let proofs = standing(&ctx).await["proofs"].clone();
    assert_eq!(proofs["seen"].as_object().unwrap().len(), 2);
    assert_eq!(proofs["conflict"], false);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn only_the_same_review_under_an_old_id_dates_the_unmarked_one() {
    // A very old row has no digest of the whole review.
    let changes: [fn(&mut Message); 4] = [
        |_| (),
        |m| m.body["evidence"] = json!("Another reading"),
        |m| m.body["receipt_checkout"]["request"] = json!(9999),
        |m| {
            m.body["main"] = json!(LATER);
            m.body["receipt_checkout"]["main"] = json!(LATER);
        },
    ];
    for (n, change) in changes.into_iter().enumerate() {
        for digest in [true, false] {
            let (mut p, unit, ctx, _a) = queued_at(carries, 81).await;
            let mut there = receipt(&asks(&p)[0], 81, NEON, "clean");
            let id = there.env.id.clone();
            change(&mut there);
            unmark(&ctx).await;
            if !digest {
                revise(&p, "coordinator", "doc.coordinator.pool", |v| {
                    let seen = v["row"]["proofs"]["seen"][&id].as_object_mut().unwrap();
                    assert!(seen.remove("original").is_some());
                })
                .await;
            }
            remake(&p);
            upgrade(&p, 79);
            inject(&p, &mut there);
            assert_eq!(there.place.seq, 81);
            // An old review is older than this word, so a new one is asked for.
            give(&ctx, &re(&p, stands(53, LATER, "missing"))).await;
            let row = standing(&ctx).await;
            let origin = &row["proofs"]["seen"][&id]["origin"];
            assert_eq!(origin["created"].is_string(), n == 0, "{n} {digest}");
            let want = if n == 0 { 1 } else { 2 };
            assert_eq!(asks(&p).len(), want, "{n} {digest}");
            keeps_contracts(&mut p, &unit);
        }
    }
}

/// Another head, and a push that returns to HEAD at 53 of today's EVT.
async fn returns(ctx: &Ctx) {
    let mut push = pr(53, "synchronized-with-files", HEAD, Some(12));
    push.body["whole"] = json!(true);
    push.body["push"] = json!(53);
    for m in [
        pr(50, "read", NEXT, Some(12)),
        push,
        pr(54, "read", HEAD, Some(12)),
        pr(55, "unlabelled", HEAD, None),
        ready(56, HEAD, Some(40)),
    ] {
        give(ctx, &m).await;
    }
}

#[tokio::test]
async fn nothing_of_an_earlier_evt_counts_in_a_visit_of_todays() {
    // A review, or a failed gate, above the place where the visit starts.
    for (reviewed, failed) in [(41, true), (81, false), (81, true)] {
        for marked in [true, false] {
            let case = format!("{reviewed} {failed} {marked}");
            let (mut p, unit, ctx, _a) = queued_at(|_| (), reviewed).await;
            // The forge said more of the head, above that place and at it.
            for seq in [53, 88] {
                let mut m = pr(seq, "read", HEAD, Some(12));
                m.env.id = format!("old-{seq}");
                give(&ctx, &m).await;
            }
            let refused = |seq| re(&p, refusal(seq, "checks_failed", "BLOCKED", false));
            let restored = kept(&p, refused(91));
            if failed {
                give(&ctx, &refused(90)).await;
            }
            let backs = usize::from(failed);
            assert_eq!(all(&p, "note.sendback").len(), backs, "{case}");
            if !marked {
                unmark(&ctx).await;
            }
            remake(&p);
            queue(&p, None).await;
            returns(&ctx).await;
            // The head is reviewed anew, and its old fault goes back to nobody.
            assert_eq!(all(&p, "note.sendback").len(), backs, "{case}");
            assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2), "{case}");
            give(&ctx, &receipt(&asks(&p)[1], 58, NEON, "clean")).await;
            assert_eq!((asked(&p).len(), asks(&p).len()), (2, 2), "{case}");
            // Nor does an old answer that comes only now end the new ask.
            give(&ctx, &restored).await;
            assert_eq!(land(&ctx).await["state"], "Queued", "{case}");
            assert_eq!(all(&p, "note.sendback").len(), backs, "{case}");
            assert_eq!((asked(&p).len(), asks(&p).len()), (2, 2), "{case}");
            // The new ask's own answer does.
            give(&ctx, &re(&p, refused(60))).await;
            assert_eq!(all(&p, "note.sendback").len(), backs + 1, "{case}");
            keeps_contracts(&mut p, &unit);
        }
    }
}

#[tokio::test]
async fn a_review_of_todays_evt_renews_an_ask_that_an_older_answer_ended() {
    for marked in [true, false] {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        give(&ctx, &status(79, LATER)).await;
        let mut no = re(&p, refusal(80, "review", "BLOCKED", false));
        no.body["main"] = json!(LATER);
        give(&ctx, &no).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2), "{marked}");
        if !marked {
            unmark(&ctx).await;
        }
        remake(&p);
        queue(&p, None).await;
        let mut again = receipt(&asks(&p)[1], 54, NEON, "clean");
        again.body["main"] = json!(LATER);
        again.body["receipt_checkout"]["main"] = json!(LATER);
        give(&ctx, &again).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (2, 2), "{marked}");
        assert!(told(&p).is_empty(), "{marked}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_undated_ask_of_an_earlier_visit_faults_no_later_one() {
    // The row has the step of the ask, or has it no more. The answer can come at
    // the very place that the ask had.
    for (stands, place) in [(true, 90), (false, 90), (true, 81), (false, 81)] {
        let (mut p, unit, ctx, _a) = queued_at(|_| (), 81).await;
        let mut late = re(&p, refusal(0, "checks_failed", "BLOCKED", false));
        late.env.id = "late".into();
        unmark(&ctx).await;
        if !stands {
            revise(&p, "coordinator", "doc.coordinator.pool", |v| {
                v["row"]["routing"]["land"] = Value::Null;
            })
            .await;
        }
        remake(&p);
        queue(&p, None).await;
        // Today's EVT is past the place of the ask already.
        upgrade(&p, place - 2);
        inject(&p, &mut late);
        assert_eq!(late.place.seq, place);
        upgrade(&p, 100);
        returns(&ctx).await;
        let case = format!("{stands} {place}");
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2), "{case}");
        give(&ctx, &late).await;
        assert!(all(&p, "note.sendback").is_empty(), "{case}");
        give(&ctx, &receipt(&asks(&p)[1], 92, NEON, "clean")).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (2, 2), "{case}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_ready_that_names_no_pull_request_counts_after_a_higher_old_close() {
    for marked in [true, false] {
        let (p, _, ctx, _a) = queued(|_| ()).await;
        let mut close = pr(80, "opened", HEAD, None);
        close.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-20T09:00:00Z"});
        give(&ctx, &close).await;
        if !marked {
            unmark(&ctx).await;
        }
        remake(&p);
        for mut m in [
            pr(50, "opened-with-files", HEAD, Some(12)),
            pr(51, "read", HEAD, Some(12)),
            pr(52, "unlabelled", HEAD, None),
        ] {
            m.env.about.as_mut().unwrap().pr = Some(41);
            give(&ctx, &m).await;
        }
        assert!(one(&ctx).await.choice.unwrap_err().contains("Ready"));
        give(&ctx, &ready(53, HEAD, None)).await;
        let c = one(&ctx).await.choice.unwrap();
        assert_eq!((c.pr, c.ready_at), (41, 53), "{marked}");
    }
}

#[tokio::test]
async fn an_event_under_an_old_comparisons_id_and_place_gives_it_no_paths() {
    for (remade, marked) in [(false, true), (true, true), (true, false)] {
        let mut wrote = writer(3);
        wrote.body["family"] = json!("gpt");
        let (p, unit, ctx) = setup_unopened(14, true, Some(MAIN), Some(wrote)).await;
        let _a = p.answer_requests(&unit).await;
        upgrade(&p, 20);
        let put = |mut m: Message, id: &str| {
            m.env.id = id.into();
            inject(&p, &mut m);
            m
        };
        let opened = || pr(0, "opened-with-files", HEAD, Some(12));
        let pushed = |kind, push: u64| {
            let mut m = pr(0, kind, HEAD, Some(12));
            m.body["push"] = json!(push);
            m
        };
        let first = put(opened(), "first");
        let late = kept(&p, put(pushed("synchronized", 72), "late"));
        let mut second = pushed("synchronized-with-files", 71);
        second.body["whole"] = json!(true);
        for m in [
            first.clone(),
            put(second, "second"),
            put(pr(0, "read", HEAD, Some(12)), "read"),
            put(ready(0, HEAD, Some(40)), "ready"),
        ] {
            give(&ctx, &m).await;
        }
        assert!(one(&ctx).await.choice.is_ok(), "{remade}");
        if !marked {
            unmark(&ctx).await;
        }
        if remade {
            remake(&p);
            upgrade(&p, first.place.seq - 2);
            let mut other = opened();
            other.body["files"] = json!(["design/card"]);
            assert_eq!(put(other, "first").place.seq, first.place.seq);
        }
        // The later push makes the second comparison stale, so the first is due.
        give(&ctx, &late).await;
        let choice = one(&ctx).await.choice;
        if remade {
            assert!(choice.unwrap_err().contains("comparison"), "{marked}");
        } else {
            assert_eq!(choice.unwrap().assessment.bar, None);
        }
    }
}

/// EVT gives this event of the task's second PR its next place.
fn on_41(p: &Player, mut m: Message, id: &str) -> Message {
    m.env.id = id.into();
    m.env.about.as_mut().unwrap().pr = Some(41);
    if m.body["pr"].is_u64() {
        m.body["pr"] = json!(41);
    }
    inject(p, &mut m);
    m
}

#[tokio::test]
async fn the_age_of_another_pull_request_dates_no_ask() {
    let closed = |mut m: Message| {
        m.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-20T09:00:00Z"});
        m
    };
    let (mut p, unit, ctx, _a) = queued_at(|_| (), 81).await;
    let mut late = re(&p, refusal(0, "checks_failed", "BLOCKED", false));
    late.env.id = "late".into();
    give(&ctx, &closed(pr(85, "opened", HEAD, None))).await;
    remake(&p);
    queue(&p, None).await;
    // All that is known of the second one is of today's EVT.
    for (m, id) in [
        (pr(0, "opened-with-files", HEAD, Some(12)), "opened-41"),
        (pr(0, "read", HEAD, Some(12)), "read-41"),
    ] {
        give(&ctx, &on_41(&p, m, id)).await;
    }
    unmark(&ctx).await;
    revise(&p, "coordinator", "doc.coordinator.pool", |v| {
        v["row"]["routing"]["land"] = Value::Null;
    })
    .await;
    upgrade(&p, 88);
    inject(&p, &mut late);
    assert_eq!(late.place.seq, 90);
    upgrade(&p, 100);
    let mut shut = closed(pr(45, "opened", HEAD, None));
    shut.env.about.as_mut().unwrap().pr = Some(41);
    give(&ctx, &shut).await;
    give(&ctx, &pr(46, "opened", HEAD, Some(12))).await;
    returns(&ctx).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    give(&ctx, &late).await;
    assert!(all(&p, "note.sendback").is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_unmarked_ask_from_before_the_prs_task_is_proved_can_still_fail() {
    let mut wrote = writer(3);
    wrote.body["family"] = json!("gpt");
    let (mut p, unit, ctx) = setup_unopened(14, true, Some(MAIN), Some(wrote)).await;
    let _a = p.answer_requests(&unit).await;
    upgrade(&p, 20);
    let mut back = pr(0, "synchronized", HEAD, None);
    back.body["push"] = json!(71);
    let said = || names(stands(0, MAIN, "holds"), "console-ask");
    // The row keeps the first place of the ask, and the newest status alone.
    for (m, id) in [
        (pr(0, "read", HEAD, None), "first-41"),
        (pr(0, "read", NEXT, None), "moved-41"),
        (back, "back-41"),
        (said(), "said-1"),
        (said(), "said-2"),
    ] {
        give(&ctx, &on_41(&p, m, id)).await;
    }
    unmark(&ctx).await;
    let failed = refusal(0, "checks_failed", "BLOCKED", false);
    for (m, id) in [
        (names(failed, "console-ask"), "failed-41"),
        (pr(0, "opened-with-files", HEAD, Some(12)), "opened-41"),
        (pr(0, "read", HEAD, Some(12)), "read-41"),
        (pr(0, "unlabelled", HEAD, None), "labels-41"),
        (ready(0, HEAD, Some(41)), "ready-41"),
    ] {
        give(&ctx, &on_41(&p, m, id)).await;
    }
    assert_eq!(all(&p, "note.sendback").len(), 1);
    keeps_contracts(&mut p, &unit);
}
