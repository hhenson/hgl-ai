//! A review that only an account's limit or allowance holds up is a wait. It
//! is asked for once when either ends, and is no question to the owner (#4138).
use super::quota::{add_account, binds, reading, resets, waiting};
use super::*;
use crate::review::routing::landing::{asked, give, keeps_contracts};
use crate::review::routing::sendbacks::{pin_update, started, unconfirmed_pin};

const OTHER: &str = "doc.bridge.seat.worker.review.demo.77";

/// Two control seats and the reviewer of demo#77 occupy all three places.
pub(in crate::review::routing) async fn fill_pin_account(p: &Player) {
    revise(p, "rules", "doc.rules.rules", |r| {
        r["accounts"]["claude-a"]["workers"] = json!(3);
    })
    .await;
    let doc = json!({"seat":{"kind":"worker","role":"review","repo":"demo","issue":77},
        "repo":"demo","issue":77,
        "bindings":[{"number":1,"model":NEON,"account":"claude-a","host":"host-a"}]});
    p.connect("bridge.host-a")
        .doc_create(OTHER, doc)
        .await
        .unwrap();
}

/// A Ready at HEAD whose review needs codex-b, under these rules. With `full`,
/// the reviewer of demo#77 has that account's one place.
async fn asking(full: bool, edit: impl FnOnce(&mut Value)) -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, _) = setup_route(14, true, false).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        if full {
            r["accounts"]["codex-b"]["workers"] = json!(1);
        }
        edit(r);
    })
    .await;
    if full {
        let doc = json!({"seat":{"kind":"worker","role":"review","repo":"demo","issue":77},
            "repo":"demo","issue":77,
            "bindings":[{"number":1,"model":NEON,"account":"codex-b","host":"host-b"}]});
        let bridge = p.connect("bridge.host-b");
        bridge.doc_create(OTHER, doc).await.unwrap();
    }
    upgrade(&p, 20);
    let m = placed(&p, "ready-1", ready(0, HEAD, Some(40)));
    (p, unit, ctx, m)
}

fn placed(p: &Player, id: &str, mut m: Message) -> Message {
    m.env.id = id.into();
    inject(p, &mut m);
    m
}

/// The reviews that wait, by their decisions.
fn parks(p: &Player) -> Vec<Message> {
    let mut said = decisions(p, "park");
    said.retain(|m| m.body.get("for").is_some());
    said
}

/// One wait for this word, and nothing else, however often the event comes.
async fn waits(p: &Player, ctx: &Ctx, m: &Message, word: &str) {
    for _ in 0..2 {
        give(ctx, m).await;
        let said = parks(p);
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(said[0].body["for"], word);
        // State passes over a decision that is not applied.
        assert_eq!(said[0].body["state"], "applied");
        assert_eq!(said[0].body["to"], Value::Null);
        assert!(decisions(p, "escalate").is_empty());
        assert_eq!((binds(p).len(), asks(p).len()), (0, 0));
    }
}

/// This event gives the one review to the account, and its replay no second.
async fn asks_once(p: &Player, ctx: &Ctx, events: [&Message; 2], account: &str) {
    for m in [events[1], events[1], events[0]] {
        give(ctx, m).await;
        let bound = binds(p);
        assert_eq!((bound.len(), asks(p).len()), (1, 1));
        assert_eq!(bound[0].body["account"], account);
    }
    let reviews = decisions(p, "review");
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].body["supersedes"], parks(p)[0].env.id);
    assert!(decisions(p, "escalate").is_empty());
    assert_eq!(waiting(ctx).await, 0);
}

/// The other task ends, and its reviewer with it.
fn ended(p: &Player, later_main: Option<&str>) -> Message {
    let mut m = event("lander/evt.lander.landed.v1.examples/ok/by-rules", 0);
    let about = m.env.about.as_mut().unwrap();
    about.repo = Some("demo".into());
    about.issue = Some(77);
    if let Some(main) = later_main {
        m.body["merge"]["resulting_main"] = json!(main);
    }
    placed(p, "landed-77", m)
}

#[tokio::test]
async fn a_review_with_a_full_account_is_asked_for_when_the_worker_there_ends() {
    // A late rules landing can name a newer main without another event to come.
    for main in [None, Some(NEXT)] {
        let (mut p, unit, ctx, m) = asking(true, |_| ()).await;
        let answering = p.answer_requests(&unit).await;
        waits(&p, &ctx, &m, "room").await;
        let end = ended(&p, main);
        asks_once(&p, &ctx, [&m, &end], "codex-b").await;
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

/// Free codex-b without moving main, which would renew a denied landing.
async fn move_reviewer(p: &Player) -> Message {
    revise(p, "bridge.host-b", OTHER, |d| {
        let next = json!({"number":2,"model":"claude-opus-5-5","account":"claude-b",
            "host":"host-b"});
        d["bindings"].as_array_mut().unwrap().push(next);
    })
    .await;
    // The example is the second binding, on claude-b.
    let mut moved = event("bridge/evt.bridge.seat.v1.examples/ok/bound", 0);
    moved.body["seat"]["role"] = json!("review");
    moved.body["seat"]["issue"] = json!(77);
    moved.body["task"]["issue"] = json!(77);
    moved.body["role"] = json!("reviewer");
    placed(p, "moved-77", moved)
}

#[tokio::test]
async fn a_review_with_a_full_account_is_asked_for_when_the_worker_there_moves() {
    let (mut p, unit, ctx, m) = asking(true, |_| ()).await;
    let answering = p.answer_requests(&unit).await;
    waits(&p, &ctx, &m, "room").await;
    let moved = move_reviewer(&p).await;
    asks_once(&p, &ctx, [&m, &moved], "codex-b").await;
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

/// Offer the reviews to codex-c as well.
fn also_codex_c(r: &mut Value) {
    for offer in r["mix"][0]["models"].as_array_mut().unwrap() {
        offer["accounts"] = json!(["codex-b", "codex-c"]);
    }
}

#[tokio::test]
async fn a_review_with_a_full_account_goes_to_one_that_the_rules_add() {
    let (mut p, unit, ctx, m) = asking(true, |_| ()).await;
    let answering = p.answer_requests(&unit).await;
    waits(&p, &ctx, &m, "room").await;
    add_account(&p, &ctx, "codex-b", "codex-c").await;
    revise(&p, "rules", "doc.rules.rules", also_codex_c).await;
    let added = placed(&p, "rules-1", changed(0));
    asks_once(&p, &ctx, [&m, &added], "codex-c").await;
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_review_park_leads_with_allowance_when_the_same_account_is_full() {
    let (p, unit, ctx, m) = asking(true, |_| ()).await;
    exhaust(&p, &ctx, "codex-b", "all", 1).await;
    let answering = p.answer_requests(&unit).await;
    waits(&p, &ctx, &m, "allowance").await;
    let park = parks(&p).pop().unwrap();
    let why = park.body["reason"].as_str().unwrap();
    assert!(
        why.contains("codex-b: account spent and account limit"),
        "{why}"
    );
    assert!(answering.findings().is_empty());
}

/// One account is spent and the other is held. The wait says the first, and the end of the
/// hold gives the review to the second.
#[tokio::test]
async fn a_review_that_waits_for_an_allowance_goes_out_when_a_hold_beside_it_ends() {
    let (mut p, unit, ctx, m) = asking_two_codex(9, |r| {
        also_codex_c(r);
        r["dispatch_hold"]["holds"] =
            json!([{"id":1,"covers":{"kind":"account","account":"codex-c"},
                "reason":"night","by":"operator","at":"20261218T120000Z"}]);
    })
    .await;
    exhaust(&p, &ctx, "codex-b", "all", 1).await;
    let answering = p.answer_requests(&unit).await;
    waits(&p, &ctx, &m, "allowance").await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["dispatch_hold"]["holds"] = json!([]);
    })
    .await;
    let mut cleared = placed(&p, "rules-1", changed(0));
    cleared.body["keys"] = json!(["dispatch_hold.1"]);
    cleared.env.id = "rules-2".into();
    inject(&p, &mut cleared);
    asks_once(&p, &ctx, [&m, &cleared], "codex-c").await;
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

/// The spent account is the only one, or stands beside a full one.
#[tokio::test]
async fn a_reading_that_shows_room_asks_for_the_review_that_waits() {
    for full in [false, true] {
        let (mut p, unit, ctx, m) = asking(full, |_| ()).await;
        let (account, word) = if full {
            add_account(&p, &ctx, "codex-b", "codex-c").await;
            revise(&p, "rules", "doc.rules.rules", also_codex_c).await;
            ("codex-c", "room")
        } else {
            ("codex-b", "allowance")
        };
        let (key, _) = reading(&ctx, account).await;
        revise(&p, "usage", &key, |r| r["limit_reached"] = json!("primary")).await;
        let answering = p.answer_requests(&unit).await;
        waits(&p, &ctx, &m, word).await;
        assert_eq!(waiting(&ctx).await, 1);
        assert!(resets(&p, &ctx).await.is_empty());
        revise(&p, "usage", &key, |r| {
            r.as_object_mut().unwrap().remove("limit_reached");
        })
        .await;
        let reset = resets(&p, &ctx).await;
        assert_eq!(reset.len(), 1, "{full}");
        asks_once(&p, &ctx, [&m, &reset[0]], account).await;
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_limit_that_gives_a_review_no_place_is_still_for_the_owner() {
    let none = |r: &mut Value| r["accounts"]["codex-b"]["workers"] = json!(0);
    let (p, unit, ctx, m) = asking(false, none).await;
    let answering = p.answer_requests(&unit).await;
    for _ in 0..2 {
        give(&ctx, &m).await;
        assert_eq!(decisions(&p, "escalate").len(), 1);
        assert!(parks(&p).is_empty());
        assert_eq!((binds(&p).len(), waiting(&ctx).await), (0, 0));
    }
    assert!(answering.findings().is_empty());
}

/// The one place is taken by the task's own first reviewer, which keeps it
/// until the task ends. No end of another task helps the last review.
#[tokio::test]
async fn a_limit_too_small_for_the_tasks_own_reviews_is_for_the_owner() {
    let (p, unit, ctx, _) = setup_route(19, true, false).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["accounts"]["codex-b"]["workers"] = json!(1);
    })
    .await;
    upgrade(&p, 20);
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &placed(&p, "ready-1", ready(0, HEAD, Some(40)))).await;
    let first = asks(&p).pop().unwrap();
    seated(&p, &first).await;
    let clean = placed(&p, "clean-1", receipt(&first, 0, NEON, "clean"));
    for _ in 0..2 {
        give(&ctx, &clean).await;
        assert_eq!(asks(&p).len(), 1);
        assert_eq!(decisions(&p, "escalate").len(), 1);
        assert!(parks(&p).is_empty());
    }
    assert!(answering.findings().is_empty());
}

/// The policy's first stage takes no CARBON, so only codex-b can have it. The
/// last review then has no place while the task goes on.
#[tokio::test]
async fn a_first_review_that_takes_the_last_ones_only_place_is_for_the_owner() {
    let (p, unit, ctx, _) = setup_route(19, true, false).await;
    add_account(&p, &ctx, "codex-b", "codex-c").await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["accounts"]["codex-b"]["workers"] = json!(1);
        for offer in r["mix"][0]["models"].as_array_mut().unwrap() {
            if offer["model"] == CARBON {
                offer["accounts"] = json!(["codex-c"]);
            }
        }
        r["mix"][1]["models"] = json!([{"model":CARBON,"accounts":["codex-b"]}]);
    })
    .await;
    upgrade(&p, 20);
    let answering = p.answer_requests(&unit).await;
    let m = placed(&p, "ready-1", ready(0, HEAD, Some(40)));
    for _ in 0..2 {
        give(&ctx, &m).await;
        let said = decisions(&p, "escalate");
        assert_eq!(said.len(), 1);
        let why = said[0].body["reason"].as_str().unwrap();
        assert!(why.contains("no landing order"), "{why}");
        assert!(parks(&p).is_empty());
        assert_eq!((binds(&p).len(), waiting(&ctx).await), (0, 0));
    }
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_older_task_with_no_policy_eligible_review_reserves_nothing() {
    for (first_review, reason) in [(true, "stage:first"), (false, "no rule matches")] {
        let (p, unit, ctx, _) = setup_route(19, true, false).await;
        add_account(&p, &ctx, "codex-b", "codex-c").await;
        revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(3);
        r["dispatch_hold"]["holds"] = json!([]);
        r["accounts"]["codex-c"]["workers"] = json!(1);
        if first_review {
            r["review"]["rule"][0]["path"][0]["stage"][1]["family_not_in"] =
                json!(["authors", "stage:first"]);
        } else {
            for rule in r["review"]["rule"].as_array_mut().unwrap() {
                rule["when"]["repo"] = json!(["another-repo"]);
            }
        }
        r["mix"] = json!([
            {"role":"review","class":"complex","models":[{"model":NEON,"accounts":["codex-b"]}]},
            {"role":"review-final","class":"complex","models":[{"model":CARBON,"accounts":["codex-c"]}]},
            {"role":"impl","class":"standard","models":[{"model":"model-a","accounts":["codex-c"]}]},
            {"role":"review","class":"standard","models":[{"model":NEON,"accounts":["claude-b"]}]}
        ]);
    })
    .await;
        upgrade(&p, 20);
        let answering = p.answer_requests(&unit).await;
        let ready = placed(&p, "ready-1", ready(0, HEAD, Some(40)));
        give(&ctx, &ready).await;
        if first_review {
            let first = asks(&p).pop().unwrap();
            seated(&p, &first).await;
            let clean = placed(&p, "clean-1", receipt(&first, 0, NEON, "clean"));
            give(&ctx, &clean).await;
        }
        assert_eq!(asks(&p).len(), usize::from(first_review));
        assert!(decisions(&p, "escalate").iter().any(|m| {
            m.body["reason"]
                .as_str()
                .is_some_and(|why| why.contains(reason))
        }));
        assert_eq!(waiting(&ctx).await, 0);

        let mut second = queued(&p, 30, 77).await;
        second.body["names"] = json!(["complexity:standard", "ready", "risk:ordinary", "tooling"]);
        give(&ctx, &second).await;
        assert_eq!(crate::room::assigned(&p), [77]);
        assert!(answering.findings().is_empty());
    }
}

/// A failed pin update needs an implementor on claude-a, which is full or
/// spent. The end of the worker there, or a reading, starts it once.
#[tokio::test]
async fn a_takeover_that_waits_for_an_account_starts_once_when_it_has_room() {
    for full in [true, false] {
        let (mut p, unit, ctx, _) = pin_update(1).await;
        let (key, _) = reading(&ctx, "claude-a").await;
        if full {
            fill_pin_account(&p).await;
        } else {
            revise(&p, "usage", &key, |r| r["limit_reached"] = json!("primary")).await;
        }
        upgrade(&p, 20);
        let answering = p.answer_requests(&unit).await;
        let m = placed(&p, "ready-1", ready(0, HEAD, Some(40)));
        waits(&p, &ctx, &m, if full { "room" } else { "allowance" }).await;
        let parked = parks(&p).remove(0);
        assert_eq!(parked.body["rule"], "gate-failed");
        assert!(all(&p, "note.sendback").is_empty());
        let next = if full {
            let mut end = event("forge/evt.forge.issue.v1.examples/ok/labelled", 0);
            end.env.about.as_mut().unwrap().repo = Some("demo".into());
            end.body = json!({"kind":"issue-closed","number":77,
                "closed_at":"2026-12-20T09:00:00Z"});
            placed(&p, "closed-77", end)
        } else {
            assert_eq!(waiting(&ctx).await, 1);
            assert!(resets(&p, &ctx).await.is_empty());
            revise(&p, "usage", &key, |r| {
                r.as_object_mut().unwrap().remove("limit_reached");
            })
            .await;
            let mut reset = resets(&p, &ctx).await;
            assert_eq!(reset.len(), 1);
            reset.remove(0)
        };
        for m in [&next, &next, &m] {
            give(&ctx, m).await;
            started(&p).await;
        }
        let back = decisions(&p, "sendback").remove(0);
        assert_eq!(back.body["supersedes"], parked.env.id);
        assert!(decisions(&p, "escalate").is_empty());
        assert_eq!(waiting(&ctx).await, 0);
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

/// The implementor of demo#11 is idle, and its next note is out. A hold keeps the turn
/// from starting, so the takeover gets the review places (#7194).
#[tokio::test]
async fn a_takeover_gets_the_review_places_of_an_author_that_a_hold_keeps() {
    for held in [false, true] {
        let (p, unit, ctx, _) = pin_update(9).await;
        implementor(&p, 11).await;
        revise(
            &p,
            "bridge.host-a",
            "doc.bridge.seat.worker.impl.demo.11",
            |d| d["bindings"][0]["step"] = json!("dec-11"),
        )
        .await;
        let mut note = event("forge/evt.forge.issue.v1.examples/ok/labelled", 0);
        note.env.id = "note-dec-11".into();
        inject(&p, &mut note);
        give(&ctx, &queued(&p, 60, 11).await).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            // Each task has two reviews.
            r["accounts"]["codex-b"]["workers"] = json!(2);
            r["fleet"]["open_prs"]["demo"] = json!(9);
            if held {
                r["dispatch_hold"]["holds"] = json!([{"covers":
                    {"kind":"task","task":{"repo":"demo","issue":11}}}]);
            }
        })
        .await;
        upgrade(&p, 20);
        let answering = p.answer_requests(&unit).await;
        let m = placed(&p, "ready-1", ready(0, HEAD, Some(40)));
        if held {
            give(&ctx, &m).await;
            started(&p).await;
        } else {
            waits(&p, &ctx, &m, "room").await;
            let why = parks(&p)[0].body["reason"].as_str().unwrap().to_owned();
            assert!(
                why.contains("demo#11") && why.contains("(in work)"),
                "{why}"
            );
        }
        assert!(answering.findings().is_empty());
    }
}

/// The forge says that the pin update conflicts and never confirms its head.
#[tokio::test]
async fn a_takeover_of_an_unconfirmed_head_starts_once_when_its_account_is_back() {
    let file = HostFile::new("unconfirmed-takeover");
    file.set("forge_conflicts = 1");
    let play = async |ctx: &Ctx, m: &Message| {
        let done = file.start(service()).handle(ctx, m).await;
        assert_eq!(done, Handled::Done, "{} {}", m.env.kind, m.place.seq);
    };
    let (mut p, unit, ctx) = unconfirmed_pin(1).await;
    let (key, _) = reading(&ctx, "claude-a").await;
    revise(&p, "usage", &key, |r| r["limit_reached"] = json!("primary")).await;
    upgrade(&p, 20);
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &placed(&p, "ready-1", ready(0, HEAD, Some(40)))).await;
    let mut clash = pr(0, "opened", HEAD, None);
    clash.body = json!({"kind":"pull-request-opened","mergeable":false});
    let clash = placed(&p, "clash-1", clash);
    for _ in 0..2 {
        play(&ctx, &clash).await;
        let said = parks(&p);
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(said[0].body["for"], "allowance");
        assert_eq!(said[0].body["rule"], "merge-conflict");
        assert_eq!((binds(&p).len(), waiting(&ctx).await), (0, 1));
    }
    assert!(resets(&p, &ctx).await.is_empty());
    revise(&p, "usage", &key, |r| {
        r.as_object_mut().unwrap().remove("limit_reached");
    })
    .await;
    let reset = resets(&p, &ctx).await;
    assert_eq!(reset.len(), 1);
    for m in [&reset[0], &reset[0], &clash] {
        play(&ctx, m).await;
        let bound = binds(&p);
        assert_eq!((bound.len(), all(&p, "note.sendback").len()), (1, 1));
        assert_eq!(bound[0].body["account"], "claude-a");
        assert_eq!(waiting(&ctx).await, 0);
    }
    let back = decisions(&p, "sendback");
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].body["supersedes"], parks(&p)[0].env.id);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_restart_at_any_write_loses_no_wait_and_asks_once() {
    for (at_end, point, after) in [
        (false, POOL, 0),
        (false, POOL, 1),
        (false, "evt.coordinator.decision", 0),
        (false, "evt.coordinator.decision", 1),
        (true, POOL, 0),
        (true, POOL, 1),
        (true, "evt.coordinator.decision", 0),
        (true, "review-inbox", 0),
        (true, "review-inbox-ack", 0),
    ] {
        let (p, unit, ctx, m) = asking(true, |_| ()).await;
        let answering = p.answer_requests(&unit).await;
        if !at_end {
            stopped(&p, &ctx, &m, point, after).await;
        }
        waits(&p, &ctx, &m, "room").await;
        let end = ended(&p, None);
        if at_end {
            stopped(&p, &ctx, &end, point, after).await;
        }
        for m in [&end, &end, &m] {
            give(&ctx, m).await;
        }
        let at = format!("{at_end} {point} {after}");
        assert_eq!(asks(&p).len(), 1, "{at}");
        assert_eq!(
            (parks(&p).len(), decisions(&p, "review").len()),
            (1, 1),
            "{at}"
        );
        // A try again asks for the same binding by the same step.
        let bound = binds(&p);
        assert!(bound.iter().all(|b| b.body == bound[0].body), "{at}");
        assert!(answering.findings().is_empty());
    }
}

/// The document of the change's own worker holds its review back. That of
/// another task in hand does not (#4394).
#[tokio::test]
async fn a_bad_seat_document_holds_back_the_review_of_its_own_task_alone() {
    let (p, unit, ctx, m) = asking(false, |_| ()).await;
    let answering = p.answer_requests(&unit).await;
    implementor(&p, 77).await;
    let other = "doc.bridge.seat.worker.impl.demo.77";
    revise(&p, "bridge.host-a", other, |d| d["turns"] = json!("none")).await;
    let own = "doc.bridge.seat.worker.impl.demo.12";
    revise(&p, "bridge.host-a", own, |d| d["turns"] = json!("none")).await;
    for _ in 0..2 {
        give(&ctx, &m).await;
        assert_eq!((binds(&p).len(), asks(&p).len()), (0, 0));
    }
    let (level, detail) = open_binds(&ctx).await;
    assert_eq!(level, hgl_ai_kit::Level::Warn);
    assert!(detail.contains(&format!("demo#12: {own}")), "{detail}");

    // The other one stays as it is.
    revise(&p, "bridge.host-a", own, |d| d["turns"] = json!([])).await;
    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 1).await.remove(0);
    for _ in 0..2 {
        give(&ctx, &due).await;
        assert_eq!(asks(&p).len(), 1);
    }
    assert!(answering.findings().is_empty());
}

/// Two-account asking fixture (`codex-b` with one slot and `codex-c` with
/// `codex_c_workers` slots) shared by the waiting-account contract tests.
async fn asking_two_codex(
    codex_c_workers: usize,
    edit: impl FnOnce(&mut Value),
) -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = asking(false, |_| ()).await;
    add_account(&p, &ctx, "codex-b", "codex-c").await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(3);
        r["dispatch_hold"]["holds"] = json!([]);
        r["accounts"]["claude-a"]
            .as_object_mut()
            .unwrap()
            .remove("models");
        r["accounts"]["codex-b"]["workers"] = json!(1);
        r["accounts"]["codex-c"]["workers"] = json!(codex_c_workers);
        edit(r);
    })
    .await;
    (p, unit, ctx, m)
}

pub(in super::super) async fn exhaust(p: &Player, ctx: &Ctx, login: &str, scope: &str, hours: i64) {
    let now = ctx.hub.clock().now();
    let (key, _) = reading(ctx, login).await;
    revise(p, "usage", &key, |r| {
        r["exhaustion"] = json!([{"scope":scope,"window":"week",
            "observed_at":hgl_ai_kit::clock::utc_stamp(now),
            "resets_at":hgl_ai_kit::clock::utc_stamp(now + chrono::Duration::hours(hours))}]);
    })
    .await;
}

async fn wait_entry(ctx: &Ctx, issue: u64) -> Value {
    let doc = ctx.hub.doc_get("doc.coordinator.allowances").await.unwrap();
    let doc = doc.unwrap();
    let list = doc.value["waits"].as_array().unwrap();
    list.iter().find(|w| w["issue"] == issue).unwrap().clone()
}

/// #6139: a review waiting for a spent account lets a disjoint task start, and
/// takes first claim on its account when virtual time passes the reset.
#[tokio::test]
async fn a_waiting_review_lets_disjoint_tasks_start_and_wins_first_claim_on_reset() {
    let (mut p, unit, ctx, m) = asking_two_codex(2, |r| {
        let mix = r["mix"].as_array_mut().unwrap();
        mix.retain(|row| row["role"] != "review-final");
        mix.extend([
            json!({"role":"impl","class":"complex","models":[{"model":"claude-opus-5-5","accounts":["claude-a"]}]}),
            json!({"role":"impl","class":"standard","models":[{"model":"claude-opus-5-5","accounts":["claude-b"]}]}),
            json!({"role":"review","class":"standard","models":[{"model":NEON,"accounts":["codex-c"]}]}),
        ]);
    })
    .await;
    let hour = chrono::Duration::hours(1);
    exhaust(&p, &ctx, "codex-b", "all", 1).await;
    let answering = p.answer_requests(&unit).await;

    // demo#12 waits for codex-b (at its limit) for its review.
    waits(&p, &ctx, &m, "allowance").await;

    // demo#77 uses disjoint accounts (claude-b, codex-c) and starts at once.
    let mut disjoint = queued(&p, 30, 77).await;
    disjoint.body["names"] = json!(["complexity:standard", "ready", "risk:ordinary", "tooling"]);
    give(&ctx, &disjoint).await;
    assert_eq!(crate::room::assigned(&p), [77]);

    // demo#66 needs codex-b too and parks with its own reason, not demo#12's.
    let overlapping = queued(&p, 31, 66).await;
    give(&ctx, &overlapping).await;
    assert_eq!(crate::room::assigned(&p), [77]);
    let park = parks(&p)
        .into_iter()
        .rfind(|d| d.env.about.as_ref().and_then(|a| a.issue) == Some(66))
        .unwrap();
    assert_eq!(park.body["for"], "allowance");
    let why = park.body["reason"].as_str().unwrap();
    assert!(why.contains("demo#66 review"), "{why}");
    assert!(!why.contains("demo#12"), "{why}");

    // Virtual time passes the reset: demo#12's waiting review gets codex-b
    // first, while demo#66 stays parked.
    upgrade(&p, 40);
    assert!(resets(&p, &ctx).await.is_empty());
    p.clock.advance(hour);
    let wake = resets(&p, &ctx).await.remove(0);
    give(&ctx, &wake).await;
    let reviews = asks(&p);
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].env.about.as_ref().unwrap().issue, Some(12));
    assert_eq!(crate::room::assigned(&p), [77]);
    let held = parks(&p)
        .into_iter()
        .rfind(|d| d.env.about.as_ref().and_then(|a| a.issue) == Some(66))
        .unwrap();
    assert_eq!(held.body["for"], "room");
    let why = held.body["reason"].as_str().unwrap();
    assert!(
        why.contains("demo#66 review") && why.contains("held for demo#12 review"),
        "{why}"
    );
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

/// #6139: dispatch records only a waiting task's own policy-eligible stage
/// offers in `doc.coordinator.allowances`, and preserves that claim across the
/// reset-to-bind interval without leaking unrelated exhausted models or
/// displacing onto a policy-ineligible fallback.
#[tokio::test]
async fn dispatch_preserves_only_refused_review_offers_through_reset() {
    let (mut p, unit, ctx, m) = asking_two_codex(1, |r| {
        // demo#12's review mix offers both NEON on codex-b (policy-eligible,
        // spent) and CARBON on claude-b (independent and usable, but rejected
        // by the stage policy).
        r["mix"] = json!([
            {"role":"review","class":"complex","models":[
                {"model":NEON,"accounts":["codex-b"]},
                {"model":CARBON,"accounts":["claude-b"]}
            ]},
            {"role":"review","class":"simple","models":[{"model":CARBON,"accounts":["codex-c"]}]},
            {"role":"impl","class":"complex","models":[{"model":"model-a","accounts":["claude-a"]}]},
            {"role":"impl","class":"standard","models":[{"model":"model-a","accounts":["claude-b"]}]},
            {"role":"review","class":"standard","models":[
                {"model":NEON,"accounts":["codex-b"]},
                {"model":NEON,"accounts":["codex-c"]}
            ]}
        ]);
    })
    .await;
    let hour = chrono::Duration::hours(1);
    exhaust(&p, &ctx, "codex-b", NEON, 1).await;
    exhaust(&p, &ctx, "codex-c", CARBON, 2).await;
    let answering = p.answer_requests(&unit).await;

    // demo#12 parks waiting for (codex-b, NEON). Dispatch writes both spent
    // offers for wakes, but records only demo#12's policy-eligible review
    // offer in `waiting` (neither the rejected CARBON fallback nor codex-c).
    waits(&p, &ctx, &m, "allowance").await;
    let wait = wait_entry(&ctx, 12).await;
    assert_eq!(
        wait["waiting"],
        json!({"review": [{"account": "codex-b", "model": NEON}]}),
        "{wait}"
    );
    assert_eq!(wait["spent"].as_array().unwrap().len(), 2, "{wait}");

    // demo#77 starts on claude-b (review fits on codex-c while codex-b is spent).
    let mut second = queued(&p, 30, 77).await;
    second.body["names"] = json!(["complexity:standard", "ready", "risk:sensitive", "tooling"]);
    give(&ctx, &second).await;
    assert_eq!(crate::room::assigned(&p), [77]);
    let impl_bind = all(&p, "req.bridge.bind")
        .into_iter()
        .rfind(|b| b.body["worker"]["issue"] == 77)
        .unwrap();
    bridge_wrote(&p, &impl_bind).await;
    let mut ready_77 = prepare_pr(&p, &ctx, 77, 41).await;

    // Virtual time passes codex-b's reset before demo#12's wake is delivered.
    // demo#77 prefers codex-b over codex-c, yet keeps codex-b free for demo#12
    // (cannot displace demo#12 onto the rejected CARBON offer on claude-b) and
    // binds on codex-c.
    p.clock.advance(hour);
    inject(&p, &mut ready_77);
    give(&ctx, &ready_77).await;
    let rev_77 = all(&p, "req.bridge.bind")
        .into_iter()
        .rfind(|b| b.body["worker"]["issue"] == 77 && b.body["worker"]["role"] == "review")
        .unwrap();
    assert_eq!(rev_77.body["account"], "codex-c");
    bridge_wrote(&p, &rev_77).await;

    // Delivering demo#12's reset wake now binds its review to codex-b.
    let wake = resets(&p, &ctx).await.remove(0);
    give(&ctx, &wake).await;
    let rev_12 = all(&p, "req.bridge.bind")
        .into_iter()
        .rfind(|b| b.body["worker"]["issue"] == 12 && b.body["worker"]["role"] == "review")
        .unwrap();
    assert_eq!(rev_12.body["account"], "codex-b");
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

/// #6139: a policy-eligible alternative that was signed out when a task parked
/// for allowance stays in the recorded eligible set, so signing it in before
/// retry frees the spent account for another task's unspent model.
#[tokio::test]
async fn a_signed_out_alternative_stays_eligible_when_it_signs_in_before_retry() {
    let (mut p, unit, ctx, m) = asking_two_codex(1, |r| {
        // demo#12 accepts NEON on codex-b (spent) and SOL on codex-c (signed
        // out). demo#77 needs codex-b's sole slot on unspent model-a with a
        // disjoint review on claude-b.
        r["mix"] = json!([
            {"role":"review","class":"complex","models":[
                {"model":NEON,"accounts":["codex-b"]},
                {"model":SOL,"accounts":["codex-c"]}
            ]},
            {"role":"impl","class":"complex","models":[{"model":"model-a","accounts":["claude-a"]}]},
            {"role":"impl","class":"standard","models":[{"model":"model-a","accounts":["codex-b"]}]},
            {"role":"review","class":"standard","models":[{"model":NEON,"accounts":["claude-b"]}]}
        ]);
    })
    .await;
    exhaust(&p, &ctx, "codex-b", NEON, 1).await;
    let answering = p.answer_requests(&unit).await;

    let out = placed(&p, "out-c", read_login(0, "host-b", "codex-c", false));
    give(&ctx, &out).await;
    waits(&p, &ctx, &m, "allowance").await;
    let wait = wait_entry(&ctx, 12).await;
    assert_eq!(
        wait["waiting"],
        json!({"review": [
            {"account": "codex-b", "model": NEON},
            {"account": "codex-c", "model": SOL}
        ]}),
        "{wait}"
    );

    // codex-c signs back in before demo#12 retries, while (codex-b, NEON)
    // remains spent. demo#12 now fits on codex-c, so demo#77 starts on codex-b.
    revise(&p, "coordinator", "doc.coordinator.allowances", |d| {
        for entry in d["logins"].as_array_mut().unwrap() {
            if entry["login"] == "codex-c" {
                entry["signed_in"] = json!(true);
            }
        }
    })
    .await;
    let mut second = queued(&p, 30, 77).await;
    second.body["names"] = json!(["complexity:standard", "ready", "risk:ordinary", "tooling"]);
    give(&ctx, &second).await;
    assert_eq!(crate::room::assigned(&p), [77]);
    let impl_bind = all(&p, "req.bridge.bind")
        .into_iter()
        .rfind(|b| b.body["worker"]["issue"] == 77)
        .unwrap();
    assert_eq!(impl_bind.body["account"], "codex-b");
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_landing_alert_does_not_replace_a_review_waiting_for_room() {
    let (mut p, unit, ctx, m) = asking(true, |r| {
        r["flow"] = json!([{"id":"quick","steps":{"join":{"needs":[]}}}]);
    })
    .await;
    p.fixtures = p.fixtures.reply(
        "req.lander.land.v1",
        hgl_ai_kit::Reply::refused("push pending"),
    );
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    assert_eq!(parks(&p).len(), 1);
    assert_eq!(decisions(&p, "escalate").len(), 1);
    assert!(asks(&p).is_empty());
    let moved = move_reviewer(&p).await;
    for _ in 0..2 {
        give(&ctx, &moved).await;
        assert_eq!(asks(&p).len(), 1);
        assert_eq!(asked(&p).len(), 1);
        assert_eq!(decisions(&p, "escalate").len(), 1);
    }
    keeps_contracts(&mut p, &unit);
}

/// A policy with a rule and a reviewer for each of these repositories, which is named
/// after it and is NEON or SOL.
fn by_repo(names: &[&str]) -> Value {
    let mut policy = policy(14);
    let mut rule = policy["rule"][0].clone();
    rule["path"].as_array_mut().unwrap().truncate(1);
    let mut rows = Vec::new();
    for name in names {
        rule["id"] = json!(name);
        rule["when"] = json!({"repo":[name]});
        rule["path"][0]["stage"][0]["reviewer"] = json!(name);
        policy["reviewers"][name] = json!({"model":[NEON, SOL]});
        rows.push(rule.clone());
    }
    policy["rule"] = json!(rows);
    policy
}

/// demo#12 waits for either account. While other#77 picks a reviewer,
/// only a change affecting demo's claim should divert it from codex-b.
#[tokio::test]
async fn a_competing_repository_can_narrow_its_claim_during_a_pick() {
    for (repo, saved) in [
        ("demo", false),
        ("third", false),
        ("demo", true),
        ("third", true),
    ] {
        let (p, unit, ctx, first) = asking_two_codex(1, |r| {
            r["mix"] = json!([
                {"role":"review","class":"complex","models":[
                    {"model":NEON,"accounts":["codex-b"]},
                    {"model":SOL,"accounts":["codex-c"]}
                ]},
                {"role":"impl","class":"complex","models":[{"model":"model-a","accounts":["claude-a"]}]}
            ]);
            r["review"] = by_repo(&["demo", "other", "third"]);
        }).await;
        exhaust(&p, &ctx, "codex-b", NEON, 1).await;
        exhaust(&p, &ctx, "codex-c", SOL, 1).await;
        let answering = p.answer_requests(&unit).await;
        waits(&p, &ctx, &first, "allowance").await;
        assert_eq!(
            wait_entry(&ctx, 12).await["waiting"]["review"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let worker = json!({"kind":"worker","role":"impl","repo":"other","issue":77});
        p.connect("bridge.host-a")
            .doc_create(
                "doc.bridge.seat.worker.impl.other.77",
                json!({"seat":worker,"repo":"other","issue":77,"bindings":[
                {"number":1,"host":"host-a","account":"claude-a","model":"model-a"}]}),
            )
            .await
            .unwrap();
        labels(&p, &ctx, 30, "other", 77, "sensitive").await;
        let mut second = prepare_pr_in(&p, &ctx, "other", 77, 41).await;
        p.clock.advance(chrono::Duration::hours(1));
        inject(&p, &mut second);

        let rules = p.connect("rules");
        let key = "doc.rules.rules";
        let mut doc = rules.doc_get(key).await.unwrap().unwrap();
        let old = doc.revision;
        let point: altered::Call = if saved {
            |name, value| {
                name == POOL
                    && row::within(value)["task"]["repo"] == "other"
                    && row::within(value)["routing"]["review"]["bind"] == true
            }
        } else {
            |name, revision| name == "doc.rules.rules" && revision.is_number()
        };
        let racing = altered::during(
            &ctx,
            point,
            Box::pin(async move {
                if saved {
                    // Narrow the rule to SOL after the order is saved. The
                    // same NEON pick still fits, but needs fresh approval.
                    let index = if repo == "demo" { 0 } else { 2 };
                    doc.value["review"]["rule"][index]["path"][0]["stage"][0]["reviewer"] =
                        json!("sol");
                } else {
                    doc.value["review"]["reviewers"][repo]["model"] = json!([NEON]);
                }
                rules.doc_update(key, doc.value, old).await.unwrap();
            }),
        );
        give(&racing, &second).await;
        let new = ctx.hub.doc_get(key).await.unwrap().unwrap().revision;
        assert_ne!(old, new);
        let reviews = decisions(&p, "review");
        assert_eq!(reviews.len(), 1);
        let revision = if repo == "demo" { new } else { old };
        let account = if repo == "demo" && !saved {
            "codex-c"
        } else {
            "codex-b"
        };
        assert_eq!(reviews[0].body["binding"]["account"], account, "{repo}");
        assert!(
            reviews[0].body["reason"]
                .as_str()
                .unwrap()
                .starts_with(&format!("rules r{}:", revision.0))
        );
        assert!(answering.findings().is_empty());
    }
}

/// demo#12 waits for either account, so demo#77 can start on codex-b. Once the policy
/// leaves demo#12 that account alone, it is kept for it, also where the policy is written
/// while the pick of demo#77 reads it (#8334).
#[tokio::test]
async fn a_claim_that_narrows_during_an_admission_keeps_its_account() {
    for narrows in [false, true] {
        let (p, unit, ctx, m) = asking_two_codex(1, |r| {
            let offer = |role: &str, class: &str, model: &str, account: &str| {
                json!({"role":role,"class":class,"models":[{"model":model,"accounts":[account]}]})
            };
            r["mix"] = json!([
                offer("review", "complex", NEON, "codex-b"),
                offer("review", "complex", SOL, "codex-c"),
                offer("impl", "complex", "model-a", "claude-a"),
                offer("impl", "standard", "model-a", "codex-b"),
                offer("review", "standard", NEON, "claude-b"),
            ]);
            r["review"] = by_repo(&["demo"]);
        })
        .await;
        exhaust(&p, &ctx, "codex-b", NEON, 1).await;
        exhaust(&p, &ctx, "codex-c", SOL, 1).await;
        let answering = p.answer_requests(&unit).await;
        waits(&p, &ctx, &m, "allowance").await;
        p.clock.advance(chrono::Duration::hours(1));

        let mut second = queued(&p, 30, 77).await;
        second.body["names"] = json!(["complexity:standard", "ready", "risk:ordinary", "tooling"]);
        if narrows {
            let policy_read: altered::Call =
                |name, revision| name == "doc.rules.rules" && revision.is_number();
            let d = crate::review::routing::landing::lands();
            altered::change_rules_during(&p, &ctx, &d, &second, policy_read, |r| {
                r["review"]["reviewers"]["demo"]["model"] = json!([NEON]);
            })
            .await;
            assert!(crate::room::assigned(&p).is_empty());
            let why = parks(&p).pop().unwrap().body["reason"].clone();
            let why = why.as_str().unwrap();
            assert!(why.contains("held for demo#12 review"), "{why}");
        } else {
            give(&ctx, &second).await;
            assert_eq!(crate::room::assigned(&p), [77]);
        }
        assert!(answering.findings().is_empty());
    }
}

/// The policy takes NEON first, and SOL by another path. A review that went to SOL while
/// the account of NEON was away is routed again once that is back (#8287).
#[tokio::test]
async fn a_review_goes_back_to_an_earlier_path_whose_account_is_back() {
    for signs_out in [true, false] {
        let (p, unit, ctx, m) = asking_two_codex(2, |r| {
            let offer = |model: &str, account: &str| {
                json!({"role":"review","class":"complex",
                    "models":[{"model":model,"accounts":[account]}]})
            };
            r["mix"] = json!([offer(NEON, "codex-b"), offer(SOL, "codex-c")]);
        })
        .await;
        let d = crate::review::routing::landing::lands();
        let handle = async |m: &Message| {
            d.kept.take_judged();
            assert_eq!(d.handle(&ctx, m).await, Handled::Done);
            d.kept.take_judged().routed
        };
        if signs_out {
            let out = placed(&p, "out-b", read_login(0, "host-b", "codex-b", false));
            handle(&out).await;
        } else {
            exhaust(&p, &ctx, "codex-b", NEON, 1).await;
        }
        let answering = p.answer_requests(&unit).await;
        handle(&m).await;
        let bound = all(&p, "req.bridge.bind").remove(0);
        assert_eq!(bound.body["account"], "codex-c");
        bridge_wrote(&p, &bound).await;
        let mut seq = 3000;
        let mut round = async || {
            seq += 1;
            handle(&closed_group::recheck(seq)).await
        };
        for _ in 0..3 {
            round().await;
        }
        assert_eq!(round().await, 0);
        assert_eq!(asks(&p).len(), 1);

        if signs_out {
            revise(&p, "coordinator", "doc.coordinator.allowances", |d| {
                for entry in d["logins"].as_array_mut().unwrap() {
                    entry["signed_in"] = json!(true);
                }
            })
            .await;
        } else {
            p.clock.advance(chrono::Duration::hours(1));
        }
        assert!(round().await > 0);
        let binds = all(&p, "req.bridge.bind");
        assert_eq!(binds.len(), 2);
        assert_eq!(binds[1].body["account"], "codex-b");
        assert!(answering.findings().is_empty());
    }
}
