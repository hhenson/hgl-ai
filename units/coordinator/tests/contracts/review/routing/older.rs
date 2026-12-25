//! New work goes out only by a reading that began after its task's journal was
//! loaded, whether or not it takes a place (#4854).
use super::rerun::{Work, answered, runs, unanswered, unfit};
use super::*;
use super::{landed, quota};
use crate::question::{answer, ask, over};
use crate::review::routing::contract_read::{contract, reads};
use crate::review::routing::followed::{follows, offer};
use crate::review::routing::landing::{self, lands};
use crate::review::routing::sendbacks::Lost;
use crate::review::routing::unserved;
use std::collections::BTreeMap;

/// The questions were just listed.
fn asked(name: &str, _: &Value) -> bool {
    name == "doc.owner.thread."
}
/// demo#11 found no account, for which the questions and the allowances were read.
fn refused(name: &str, pool: &Value) -> bool {
    name == "doc.coordinator.pool" && pool["row"]["task"]["issue"] == 11
}

/// The row that the pool holds.
async fn pool(ctx: &Ctx) -> Value {
    let pool = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
    pool.unwrap().value["row"].clone()
}

/// The account of this reading has no allowance left.
async fn spend(p: &Player, reading: &str) {
    revise(p, "usage", reading, |r| {
        r["limit_reached"] = json!("primary")
    })
    .await;
}

/// All that was sent, each try of it, with the decisions but for those that ask for
/// nothing.
fn out(p: &Player) -> Vec<String> {
    let stored = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    let stored: BTreeMap<_, _> = stored.map(|m| (m.env.id.clone(), m)).collect();
    let sent = p.hub.sent_calls().into_iter();
    sent.filter_map(|(_, id)| {
        let m = stored.get(&id)?;
        let kind = &m.env.kind;
        let action = m.body["action"].as_str().unwrap_or_default();
        match kind.as_str() {
            "evt.coordinator.decision" if matches!(action, "park" | "again" | "candidate") => None,
            "evt.coordinator.decision" => Some(action.to_owned()),
            _ if kind.starts_with("note.") || kind.starts_with("req.") => Some(kind.clone()),
            _ => None,
        }
    })
    .collect()
}

/// What is due for demo#12, and was not asked for while the settings only followed
/// the repository.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Due {
    /// A turn failed. Its account has room.
    Repeat,
    /// The forge refused a Ready.
    Refused,
    /// The builder refused the change of a Ready.
    Unbuilt,
    /// A build was not run.
    Build,
    /// The same, and the last try got no answer.
    BuildAgain,
    /// The review of a landed change, whose reviewer's turn failed.
    Landed,
    /// The same, whose first note was lost.
    LandedUnsent,
    /// The designer's read, and the first review beside it.
    Read,
    /// The review, whose reviewer's turn failed.
    Review,
    /// A review with findings.
    Findings,
    /// The architect's sign-off.
    Signoff,
    /// A clean review.
    Land,
    /// The same, and the lander gave no answer.
    LandAgain,
}

/// Each, with the kind that goes out for it.
const DUE: [(Due, &str); 13] = [
    (Due::Repeat, "note.assign"),
    (Due::Refused, "note.sendback"),
    (Due::Unbuilt, "note.assign"),
    (Due::Build, "req.builder.again"),
    (Due::BuildAgain, "req.builder.again"),
    (Due::Landed, "note.review"),
    (Due::LandedUnsent, "note.review"),
    (Due::Read, "note.assign"),
    (Due::Review, "note.review"),
    (Due::Findings, "note.sendback"),
    (Due::Signoff, "note.signoff"),
    (Due::Land, "req.lander.land"),
    (Due::LandAgain, "req.lander.land"),
];

impl Due {
    fn service(self) -> Dispatch {
        match self {
            Self::Read => reads(),
            _ => lands(),
        }
    }
    /// The task that it is of.
    fn issue(self) -> u64 {
        match self {
            Self::Landed | Self::LandedUnsent => landed::U,
            _ => 12,
        }
    }
    /// The world up to the event that makes it due, and that event.
    async fn setup(self) -> (Player, UnitToml, Ctx, Message) {
        let build = Work { test: false };
        match self {
            Self::Repeat | Self::Refused | Self::Unbuilt => {
                let (p, unit, ctx) = quota::writing(&["claude-a"]).await;
                let m = match self {
                    Self::Repeat => failed(&p, "crash-1", |_| ()),
                    Self::Refused => {
                        let ready = unserved::sent(&p, &ctx, "ready-1").await;
                        unserved::refused(&p, &ready, "worker")
                    }
                    _ => build.ends(&p, 0, unfit).await,
                };
                (p, unit, ctx, m)
            }
            Self::Build | Self::BuildAgain => {
                let (p, unit, ctx, _) = answered(&build, runs(&build, 1)).await;
                let m = build.ends(&p, 0, |_| ()).await;
                if self == Self::BuildAgain {
                    play(&ctx, &m).await;
                    unanswered(&build, &p, &ctx, 60).await;
                }
                (p, unit, ctx, m)
            }
            Self::Landed | Self::LandedUnsent => {
                let (p, unit, ctx) = landed::setup_landed().await;
                let answering = p.answer_requests(&unit).await;
                if self == Self::LandedUnsent {
                    let d = Dispatch {
                        notes: Arc::new(Lost {
                            kind: "note.review",
                            written: false,
                        }),
                        ..service()
                    };
                    let m = landed::wanted("rel-1", |_| ());
                    d.request(&ctx, &m).await;
                    bridge_wrote(&p, &all(&p, "req.bridge.bind")[0]).await;
                    let m = landed::issue(&p, "issue-opened");
                    return (p, unit, ctx, m);
                }
                landed::accepted(&ctx, "rel-1").await;
                bridge_wrote(&p, &all(&p, "req.bridge.bind")[0]).await;
                let m = landed::turn_of(&p, "failed", "crash-1", &asks(&p)[0]);
                assert!(answering.findings().is_empty());
                (p, unit, ctx, m)
            }
            Self::Read => contract(19).await,
            Self::Signoff => setup_route(19, true, true).await,
            Self::Review | Self::Findings | Self::Land | Self::LandAgain => {
                let (p, unit, ctx, ask) = quota::reviewing(false).await;
                if self == Self::Review {
                    let m = reviewer_turn(&p, "failed", "crash-1", &ask, |_| ());
                    return (p, unit, ctx, m);
                }
                let verdict = if self == Self::Findings {
                    "findings"
                } else {
                    "clean"
                };
                let mut m = receipt(&ask, 0, NEON, verdict);
                m.env.id = "receipt-1".into();
                inject(&p, &mut m);
                if self == Self::LandAgain {
                    let land = lands();
                    let (end, ()) = tokio::join!(land.handle(&ctx, &m), async {
                        p.hub.until(|_| !landing::asked(&p).is_empty()).await;
                        p.clock.advance(chrono::Duration::seconds(30));
                    });
                    assert_eq!(end, Handled::Done);
                }
                (p, unit, ctx, m)
            }
        }
    }
}

/// The event that judges demo#11, for which nothing is due, and then each task whose
/// work was kept: the owner has answered about it.
async fn first_task(p: &Player, ctx: &Ctx) -> Message {
    ask(p, "q-0123abcd", Some("demo#11")).await;
    let first = queued(p, 60, 11).await;
    assert_eq!(follows().handle(ctx, &first).await, Handled::Done);
    answer(p, "q-0123abcd", "answered").await;
    over(p, ctx, 1).await
}

/// The owner is asked about this task, if `since`.
fn owner_asks(p: &Arc<Player>, since: bool, issue: u64) -> altered::Event {
    let p = p.clone();
    Box::pin(async move {
        if since {
            ask(&p, "q-89abcdef", Some(&format!("demo#{issue}"))).await;
        }
    })
}

/// The settings serve the repository again. demo#11, for which nothing is due, is
/// judged first, and then the owner is asked about the task whose work is due.
#[tokio::test]
async fn work_that_is_due_waits_for_a_question_asked_since_the_task_before() {
    for (due, kind) in DUE {
        for since in [false, true] {
            let (p, unit, ctx, m) = due.setup().await;
            assert_eq!(follows().handle(&ctx, &m).await, Handled::Done, "{due:?}");
            let wake = first_task(&p, &ctx).await;
            p.clock.advance(chrono::Duration::seconds(3600));

            let before = out(&p);
            let p = Arc::new(p);
            let answering = p.answer_requests(&unit).await;
            let ctx = altered::during(&ctx, asked, owner_asks(&p, since, due.issue()));
            let done = due.service().handle(&ctx, &wake).await;
            assert_eq!(done, Handled::Done, "{due:?}");
            let sent = out(&p).split_off(before.len());
            if since {
                assert_eq!(sent, Vec::<String>::new(), "{due:?}");
                let held = quota::held(&ctx).await;
                assert_eq!(held.len(), 1, "{due:?}");
            } else {
                assert!(sent.iter().any(|k| k == kind), "{due:?}: {sent:?}");
            }
            assert!(answering.findings().is_empty());
        }
    }
}

/// The mix can offer claude-c, which has no allowance left.
async fn spent_account(p: &Player, ctx: &Ctx) {
    quota::add_account(p, ctx, "claude-a", "claude-c").await;
    let (key, _) = quota::reading(ctx, "claude-c").await;
    spend(p, &key).await;
}

/// The implementor of demo#11 ran out on claude-c.
async fn no_account(p: &Player, ctx: &Ctx) {
    implementor(p, 11).await;
    revise(
        p,
        "bridge.host-a",
        "doc.bridge.seat.worker.impl.demo.11",
        |d| d["bindings"][0]["account"] = json!("claude-c"),
    )
    .await;
    play(ctx, &queued(p, 60, 11).await).await;
    for name in ["wrote-11", "quota-11"] {
        let example = if name == "wrote-11" {
            "started"
        } else {
            "failed"
        };
        let m = turn(p, example, name, |m| {
            if name == "quota-11" {
                quota::on_quota(m, "claude-c");
            }
            m.env.about.as_mut().unwrap().issue = Some(11);
            m.body["seat"]["issue"] = json!(11);
            m.body["task"]["issue"] = json!(11);
        });
        play(ctx, &m).await;
    }
}

/// The retry of a landed change's review was cut before its decision, with or without
/// a rules change. demo#11 finds no account, and since then the reviewer's own is spent.
#[tokio::test]
async fn an_unsent_review_of_a_landed_change_is_planned_by_a_reading_of_its_own() {
    for revised in [false, true] {
        for since in ["nothing", "a question", "a spent account"] {
            let (p, unit, ctx, crash) = Due::Landed.setup().await;
            spent_account(&p, &ctx).await;
            quota::offered(&p, &["claude-c"]).await;
            let answering = p.answer_requests(&unit).await;
            p.hub.cut("evt.coordinator.decision", 0);
            let cut = service().handle(&ctx, &crash).await;
            assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
            let order = &pool(&ctx).await["routing"]["review"];
            assert_eq!(
                (&order["sent"], &order["bind"]),
                (&json!(false), &json!(false))
            );
            let picked = order["revision"].clone();

            no_account(&p, &ctx).await;
            assert_eq!((asks(&p).len(), quota::waiting(&ctx).await), (1, 1));
            if revised {
                revise(&p, "rules", "doc.rules.rules", |r| {
                    r["tasks_in_hand"] = json!(1)
                })
                .await;
            }
            let rules = ctx.hub.doc_get("doc.rules.rules").await.unwrap().unwrap();
            assert_eq!(json!(rules.revision) != picked, revised);
            let (own, _) = quota::reading(&ctx, "codex-b").await;

            let known = quota::binds(&p).len();
            let p = Arc::new(p);
            let event = {
                let p = p.clone();
                async move {
                    match since {
                        "a question" => ask(&p, "q-0123abcd", Some("demo#73")).await,
                        "a spent account" => spend(&p, &own).await,
                        _ => {}
                    }
                }
            };
            let m = offer(&p, "rules-1");
            let ctx = altered::during(&ctx, refused, Box::pin(event));
            play(&ctx, &m).await;
            let sent = usize::from(since == "nothing");
            assert_eq!(asks(&p).len(), 1 + sent, "{revised} {since}");
            assert_eq!(quota::binds(&p).len(), known, "{revised} {since}");
            let waits = 1 + usize::from(since == "a spent account");
            assert_eq!(quota::waiting(&ctx).await, waits, "{revised} {since}");
            assert_eq!(
                quota::held(&ctx).await.len(),
                usize::from(since == "a question"),
                "{revised} {since}"
            );
            assert!(answering.findings().is_empty());
        }
    }
}

/// demo#11 and then demo#12 ran out. The first finds no account. The second's own
/// has room again, so nothing is bound for its note.
#[tokio::test]
async fn a_repeat_on_the_same_binding_goes_by_a_reading_of_its_own() {
    for since in ["nothing", "a question", "a spent account"] {
        let (p, unit, ctx) = quota::writing(&["claude-c"]).await;
        spent_account(&p, &ctx).await;
        play(&ctx, &quota::author_ran_out(&p)).await;

        no_account(&p, &ctx).await;
        assert_eq!(quota::waiting(&ctx).await, 2);
        quota::read_again(&p, &ctx, "claude-a").await;
        let (own, _) = quota::reading(&ctx, "claude-a").await;

        let p = Arc::new(p);
        let answering = p.answer_requests(&unit).await;
        let event = {
            let p = p.clone();
            async move {
                match since {
                    "a question" => ask(&p, "q-0123abcd", Some("demo#12")).await,
                    "a spent account" => spend(&p, &own).await,
                    _ => {}
                }
            }
        };
        let rules = offer(&p, "rules-1");
        let ctx = altered::during(&ctx, refused, Box::pin(event));
        play(&ctx, &rules).await;
        let notes = all(&p, "note.assign");
        let to: Vec<_> = notes.iter().map(|m| json!(m.env.recipient())).collect();
        if since == "nothing" {
            assert_eq!(to, [worker().unwrap()]);
        } else {
            assert_eq!(to, Vec::<Value>::new(), "{since}");
        }
        assert!(quota::binds(&p).is_empty(), "{since}");
        assert!(answering.findings().is_empty());
    }
}

/// The bind of demo#12's implementor is asked for again, which ends the reading. Its
/// review is due after that, and is judged by new places, but the questions are of
/// the old reading.
#[tokio::test]
async fn new_places_do_not_vouch_for_the_questions_of_an_older_reading() {
    for since in [false, true] {
        let (p, unit, ctx, _) = setup_route(14, true, false).await;
        upgrade(&p, 20);
        quota::offered(&p, &["claude-a", "claude-b"]).await;
        let mut m = ready(0, HEAD, Some(40));
        m.env.id = "ready-12".into();
        inject(&p, &mut m);
        for m in [quota::author_ran_out(&p), m] {
            assert_eq!(follows().handle(&ctx, &m).await, Handled::Done);
        }
        let wake = first_task(&p, &ctx).await;
        let answering = p.answer_requests(&unit).await;
        p.hub.cut("evt.coordinator.decision", 0);
        let cut = lands().handle(&ctx, &offer(&p, "rules-1")).await;
        assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
        assert_eq!(out(&p), ["req.bridge.bind"]);

        let p = Arc::new(p);
        let ctx = altered::during(&ctx, asked, owner_asks(&p, since, 12));
        landing::give(&ctx, &wake).await;
        // The bind is out, so its note follows.
        assert_eq!(all(&p, "note.assign").len(), 1);
        assert_eq!(asks(&p).len(), usize::from(!since));
        assert!(answering.findings().is_empty());
    }
}

/// The reviewer has a bind that is not known to be written, and the rules offer the
/// one it has again. The owner is asked while the bridge makes that bind void.
#[tokio::test]
async fn a_step_is_judged_again_after_the_wait_for_a_void() {
    for since in [false, true] {
        let (p, unit, ctx, first) = quota::reviewing(false).await;
        let mut offers = Value::Null;
        revise(&p, "rules", "doc.rules.rules", |r| {
            offers = r["mix"][0]["models"].clone();
        })
        .await;
        landed::withdraw(&p, NEON).await;
        let answering = p.answer_requests(&unit).await;
        let crash = reviewer_turn(&p, "failed", "crash-1", &first, |_| ());
        p.hub.cut("evt.coordinator.decision", 0);
        let cut = lands().handle(&ctx, &crash).await;
        assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
        let second = quota::binds(&p).pop().unwrap();
        assert_eq!(second.body["number"], 2);
        assert!(answering.findings().is_empty());
        drop(answering);

        revise(&p, "rules", "doc.rules.rules", |r| {
            r["mix"][0]["models"] = offers;
        })
        .await;
        let rules = offer(&p, "rules-1");
        let service = lands();
        let (end, answering) = tokio::join!(service.handle(&ctx, &rules), async {
            p.hub.until(|_| quota::binds(&p).len() > 2).await;
            let void = quota::binds(&p).pop().unwrap();
            assert_eq!(void.body["void"], true);
            if since {
                ask(&p, "q-0123abcd", Some("demo#12")).await;
            }
            let key = "doc.bridge.seat.worker.review.demo.12";
            revise(&p, "bridge.host-b", key, |d| d["voided"] = json!([2])).await;
            let reply = Reply::done().body(&void.env.id);
            let bridge = p.connect("bridge.host-b");
            bridge.answer(&void, reply).await.unwrap();
            p.answer_requests(&unit).await
        });
        assert_eq!(end, Handled::Done);
        // No other is bound, so its note goes to the same binding.
        assert_eq!(quota::binds(&p).len(), 3);
        assert_eq!(asks(&p).len(), 2 - usize::from(since));
        assert!(answering.findings().is_empty());
    }
}

/// A change of this task under review, whose reviewer the bridge has bound.
async fn reviewed(p: &Player, ctx: &Ctx, issue: u64, pull: u64) {
    let from = p.hub.stored().len() as u64;
    labels(p, ctx, from, "demo", issue, "sensitive").await;
    implementor(p, issue).await;
    let mut wrote = writer(0);
    wrote.body["family"] = json!("gpt");
    wrote.body["id"] = json!(format!("20261220T090000Z-w{issue}"));
    for key in ["seat", "task"] {
        wrote.body[key]["issue"] = json!(issue);
    }
    let mut unlabelled = pr(0, "unlabelled", HEAD, None);
    let mut opened = pr(0, "opened-with-files", HEAD, Some(issue));
    let mut main = pr(0, "read", HEAD, Some(issue));
    let mut asks = ready(0, HEAD, Some(pull));
    for m in [&mut unlabelled, &mut opened, &mut main] {
        m.env.about.as_mut().unwrap().pr = Some(pull);
    }
    asks.env.about.as_mut().unwrap().issue = Some(issue);
    asks.body = json!({"text":"Ready"});
    wrote.env.about = None;
    let events = [
        &mut wrote,
        &mut unlabelled,
        &mut opened,
        &mut main,
        &mut asks,
    ];
    for (n, m) in events.into_iter().enumerate() {
        m.env.id = format!("{issue}-{n}");
        inject(p, m);
        landing::give(ctx, m).await;
    }
    bridge_wrote(p, all(p, "req.bridge.bind").last().unwrap()).await;
}

/// How often a rules event lists what the tasks are judged by, with this many under
/// review.
async fn lists(tasks: u64) -> usize {
    let (p, unit, ctx) = setup_unopened(14, true, Some(MAIN), None).await;
    upgrade(&p, 20);
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["accounts"]["codex-b"]["workers"] = json!(999);
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    for n in 0..tasks {
        reviewed(&p, &ctx, 100 + n, 200 + n).await;
    }
    assert_eq!(asks(&p).len() as u64, tasks);
    let before = out(&p);
    let rules = offer(&p, "rules-1");
    let (counting, calls) = altered::counted(&ctx);
    landing::give(&counting, &rules).await;
    assert_eq!(out(&p), before);
    assert!(answering.findings().is_empty());
    let calls = calls.lock().unwrap();
    calls
        .iter()
        .filter(|c| *c == "doc_keys doc.owner.thread.")
        .count()
}

#[tokio::test]
async fn requests_that_stand_cost_no_reading() {
    let (few, many) = tokio::join!(lists(20), lists(40));
    assert_eq!((few, many), (1, 1));
}
