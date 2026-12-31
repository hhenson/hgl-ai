//! A worker's own build or test run that was not run is asked for again
//! (#3729).
use super::quota::{author_ran_out, writing};
use super::*;
use crate::review::routing::followed::{follows, offer};
use crate::step::over;
use hgl_ai_kit::Level;
use std::collections::BTreeSet;

const SEAT: &str = "doc.state.seat.worker.impl.demo.12";
const TIMES: [&str; 5] = ["100100", "100200", "100300", "100400", "100500"];

/// The build or the run of this try, and what a worker waits for.
pub(in crate::review::routing) struct Work {
    pub test: bool,
}
const WORKS: [Work; 2] = [Work { test: false }, Work { test: true }];

impl Work {
    fn id(&self, n: usize) -> String {
        format!("20261220-{}-ab0007", TIMES[n])
    }
    fn kind(&self) -> &'static str {
        if self.test { "test" } else { "build" }
    }
    fn contract(&self) -> &'static str {
        if self.test {
            "req.tester.again.v1"
        } else {
            "req.builder.again.v2"
        }
    }
    fn asked(&self, p: &Player) -> Vec<Message> {
        let kind = self.contract().rsplit_once('.').unwrap().0;
        all(p, kind)
    }
    /// The work of this try was not run, and state shows the wait.
    pub async fn ends(&self, p: &Player, n: usize, edit: impl FnOnce(&mut Message)) -> Message {
        let path = if self.test {
            "tester/evt.tester.not_run.v1.examples/ok/custom-topic"
        } else {
            "builder/evt.builder.not_run.v1.examples/ok/ready-worker"
        };
        let mut m = event(path, 0);
        m.env.id = format!("not-run-{n}");
        let about = m.env.about.as_mut().unwrap();
        about.issue = Some(12);
        about.ask = Some("ask-1".into());
        m.body["id"] = json!(self.id(n));
        m.body["notify_parts"] = worker().unwrap();
        m.body["reason"] = json!("tester restarted token=sekrit-0123456789");
        edit(&mut m);
        inject(p, &mut m);
        let on = if self.test { "test" } else { "build" };
        let id = if self.test { "run_id" } else { "build_id" };
        let about = m.env.about.as_ref().unwrap();
        let ask = about.ask.as_deref().unwrap_or("ask-1");
        let waits = json!({"on":on,"since":"20261220T100000Z","ask":ask,
            "result":"not-run","reason":"tester restarted",id:m.body["id"]});
        shows(p, m.place.seq, Some(waits)).await;
        m
    }
    /// The same ask has a newer record of its producer, which runs.
    async fn by_hand(&self, p: &Player, n: usize) {
        self.record(p, &self.id(n), None).await;
    }

    async fn record(&self, p: &Player, id: &str, retry_of: Option<&str>) {
        let (unit, prefix, path) = if self.test {
            ("tester", "doc.tester.run", "tester/doc.tester.run.v2")
        } else {
            (
                "builder",
                "doc.builder.build",
                "builder/doc.builder.build.v2",
            )
        };
        let dir = Path::new(CONTRACTS).join(format!("{path}.examples/ok"));
        let mut all: Vec<_> = std::fs::read_dir(dir).unwrap().collect();
        all.sort_by_key(|f| f.as_ref().unwrap().path());
        let docs = all.into_iter().map(|f| {
            let text = std::fs::read_to_string(f.unwrap().path()).unwrap();
            serde_json::from_str::<Value>(&text).unwrap()
        });
        let mut doc = docs
            .into_iter()
            .find(|d| d["asked"]["request"]["env"]["id"].is_string())
            .unwrap();
        doc["id"] = json!(id);
        doc["asked"]["request"]["env"]["id"] = json!("ask-1");
        if let Some(old) = retry_of {
            doc["retry_of"] = json!(old);
        }
        let key = format!("{prefix}.{id}");
        let hub = p.connect(&p.identity(unit));
        hub.doc_create(&key, doc).await.unwrap();
    }
}

/// State has folded this place, and the worker waits for this.
async fn shows(p: &Player, place: u64, waits: Option<Value>) {
    let mut doc = example("state/doc.state.seat.v2.examples/ok/v3-worker-bound.json");
    doc["parts"] = worker().unwrap();
    doc["task"] = json!({"repo":"demo","issue":12});
    doc["folded"] = json!({"place":place,"id":"folded"});
    if let Some(waits) = waits {
        doc["waits"] = waits;
    }
    let hub = p.connect("state");
    match hub.doc_get(SEAT).await.unwrap() {
        Some(d) => hub.doc_update(SEAT, doc, d.revision).await.unwrap(),
        None => hub.doc_create(SEAT, doc).await.unwrap(),
    };
}

fn told(p: &Player) -> Vec<Message> {
    let mut said = decisions(p, "escalate");
    said.retain(|m| m.body["rule"] == "not-run");
    said
}
fn wakes(p: &Player) -> Vec<Message> {
    let mut said = decisions(p, "again");
    said.retain(|m| m.body["rule"] == "run-again");
    said
}
/// Let this many seconds pass, and take the wake if one is due.
pub(super) async fn after(p: &Player, ctx: &Ctx, seconds: i64, due: bool) {
    p.clock.advance(chrono::Duration::seconds(seconds));
    if due {
        let n = wakes(p).len();
        let watch = tokio::spawn(hgl_ai_coordinator::watch(
            ctx.hub.clone(),
            Default::default(),
            Default::default(),
        ));
        p.hub.until(|_| wakes(p).len() > n).await;
        watch.abort();
        play(ctx, wakes(p).last().unwrap()).await;
    } else {
        // An event of the task, which asks for nothing before the time.
        play(ctx, &passing(p)).await;
    }
}
/// Some event of the task that says nothing of the wait.
fn passing(p: &Player) -> Message {
    turn(
        p,
        "started",
        &format!("turn-{}", p.hub.stored().len()),
        |_| (),
    )
}
/// The next try goes out after this many seconds, and no reply comes in time.
pub(super) async fn unanswered(work: &Work, p: &Player, ctx: &Ctx, seconds: i64) {
    let n = work.asked(p).len();
    p.clock.advance(chrono::Duration::seconds(seconds));
    let m = passing(p);
    let d = played(false);
    let (end, ()) = tokio::join!(d.handle(ctx, &m), async {
        p.hub.until(|_| work.asked(p).len() > n).await;
        p.clock.advance(chrono::Duration::seconds(30));
    });
    assert_eq!(end, Handled::Done);
}
/// The second ask of the same worker.
fn second(m: &mut Message) {
    m.env.about.as_mut().unwrap().ask = Some("ask-2".into());
}
/// Its request is at fault, and it is no Ready.
fn invalid(m: &mut Message) {
    m.body["not_run_cause"] = json!("invalid-request");
    if m.env.kind == "evt.builder.not_run" {
        m.body["purpose"] = json!("iterate");
    }
}
pub(super) async fn answered(work: &Work, reply: Reply) -> (Player, UnitToml, Ctx, Answering) {
    let (mut p, unit, ctx) = coding().await;
    p.fixtures = p.fixtures.reply(work.contract(), reply);
    let a = p.answer_requests(&unit).await;
    (p, unit, ctx, a)
}
pub(super) fn runs(work: &Work, n: usize) -> Reply {
    let mut reply = Reply::accepted();
    reply.value = Some(json!({"id":work.id(n)}));
    reply
}

#[tokio::test]
async fn a_fenced_ready_test_is_left_for_the_builder_to_replace() {
    let work = Work { test: true };
    let (p, unit, ctx, a) = answered(&work, runs(&work, 1)).await;
    let mut run = example("tester/doc.tester.run.v2.examples/ok/ready-fenced-after-absence.json");
    let m = work
        .ends(&p, 0, |m| {
            m.body["status"] = json!("not-run");
            m.body["kind"] = json!("release");
            m.body["build"] = run["build"].clone();
            m.body.as_object_mut().unwrap().remove("not_run_cause");
        })
        .await;
    run["id"] = m.body["id"].clone();
    run["head"] = m.body["head"].clone();
    run["asked"]["event"]["ask"] = json!("ask-1");
    run["asked"]["event"]["notify_parts"] = worker().unwrap();
    run["notify_parts"] = worker().unwrap();
    p.connect(&p.identity("tester"))
        .doc_create(&format!("doc.tester.run.{}", work.id(0)), run)
        .await
        .unwrap();
    play(&ctx, &m).await;
    after(&p, &ctx, 60, false).await;
    assert!(work.asked(&p).is_empty());
    // A later build's own retry survives a delayed copy of this fence.
    let newer = work.ends(&p, 1, |_| ()).await;
    play(&ctx, &newer).await;
    let mut late = m;
    late.env.id = "late-fence".into();
    inject(&p, &mut late);
    play(&ctx, &late).await;
    after(&p, &ctx, 60, false).await;
    let retries = work.asked(&p);
    assert_eq!(retries.len(), 1);
    assert_eq!(retries[0].body["id"], work.id(1));
    assert!(told(&p).is_empty());
    assert!(a.findings().is_empty(), "{:?}", a.findings());
    assert_eq!(p.refused_reads(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn each_target_is_asked_again_with_no_hand_step() {
    for work in WORKS {
        let (mut p, unit, ctx, a) = answered(&work, runs(&work, 1)).await;
        let m = work.ends(&p, 0, |_| ()).await;
        // The event comes twice, and at a later place after a restart.
        for _ in 0..2 {
            play(&ctx, &m).await;
        }
        after(&p, &ctx, 59, false).await;
        assert!(work.asked(&p).is_empty());
        let wait = decisions(&p, "park").pop().unwrap();
        let reason = wait.body["reason"].as_str().unwrap();
        assert_eq!(wait.body["rule"], "not-run");
        assert!(reason.starts_with("nothing runs: "), "{reason}");
        assert!(
            reason.contains(&work.id(0)) && !reason.contains("sekrit"),
            "{reason}"
        );
        assert!(reason.ends_with("try 1 of 3"), "{reason}");

        after(&p, &ctx, 1, true).await;
        let sent = work.asked(&p);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].body, json!({"id":work.id(0)}));
        // The run is under way: neither the event again nor time asks twice.
        play(&ctx, &m).await;
        after(&p, &ctx, 86_400, false).await;
        assert_eq!(work.asked(&p).len(), 1);
        assert!(told(&p).is_empty());
        assert!(a.findings().is_empty(), "{:?}", a.findings());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
        assert_eq!(p.refused_reads(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn work_is_asked_again_only_once_the_owner_has_answered() {
    use crate::question::{answer, ask, over};
    for work in WORKS {
        let (mut p, unit, ctx, a) = answered(&work, runs(&work, 1)).await;
        play(&ctx, &work.ends(&p, 0, |_| ()).await).await;
        ask(&p, "q-0123abcd", Some("demo#12")).await;
        after(&p, &ctx, 60, true).await;
        assert!(work.asked(&p).is_empty());
        answer(&p, "q-0123abcd", "answered").await;
        play(&ctx, &over(&p, &ctx, 1).await).await;
        assert_eq!(work.asked(&p).len(), 1);
        assert!(a.findings().is_empty(), "{:?}", a.findings());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
        assert_eq!(p.refused_reads(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn the_last_try_that_is_not_run_tells_the_controller_once() {
    for work in WORKS {
        let (mut p, unit, ctx, _a) = answered(&work, runs(&work, 1)).await;
        for (n, wait) in [60, 120, 240].into_iter().enumerate() {
            play(&ctx, &work.ends(&p, n, |_| ()).await).await;
            after(&p, &ctx, wait - 1, false).await;
            assert_eq!(work.asked(&p).len(), n);
            after(&p, &ctx, 1, true).await;
            assert_eq!(work.asked(&p).len(), n + 1);
        }
        let last = work.ends(&p, 3, |_| ()).await;
        for _ in 0..2 {
            play(&ctx, &last).await;
            after(&p, &ctx, 86_400, false).await;
        }
        let said = told(&p);
        assert_eq!((said.len(), work.asked(&p).len()), (1, 3));
        assert_eq!(said[0].body["to"], "controller");
        let command = if work.test { "test" } else { "build" };
        let hand = format!("hgl-ai {command} again {}", work.id(3));
        for part in ["again 3 times", "tester restarted", &hand] {
            assert!(
                reason(&said[0]).contains(part),
                "{part}: {}",
                reason(&said[0])
            );
        }
        assert!(!reason(&said[0]).contains("sekrit"));
        // By hand it runs, or is not run once more: that count begins anew.
        play(&ctx, &work.ends(&p, 4, |_| ()).await).await;
        after(&p, &ctx, 60, true).await;
        assert_eq!((told(&p).len(), work.asked(&p).len()), (1, 4));
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn work_that_was_asked_again_by_hand_is_left_alone() {
    for work in WORKS {
        for in_state in [false, true] {
            let (p, _, ctx, _a) = answered(&work, runs(&work, 1)).await;
            let m = work.ends(&p, 0, |_| ()).await;
            play(&ctx, &m).await;
            if in_state {
                shows(&p, m.place.seq + 1, None).await;
            } else {
                work.by_hand(&p, 1).await;
            }
            after(&p, &ctx, 60, true).await;
            after(&p, &ctx, 86_400, false).await;
            assert!(work.asked(&p).is_empty(), "{in_state}");
            assert!(told(&p).is_empty());
        }
    }
}

#[tokio::test]
async fn a_wait_that_state_does_not_show_yet_is_looked_at_again() {
    let work = Work { test: true };
    let (p, _, ctx, _a) = answered(&work, runs(&work, 1)).await;
    let m = work.ends(&p, 0, |_| ()).await;
    shows(&p, m.place.seq - 1, None).await;
    play(&ctx, &m).await;
    after(&p, &ctx, 60, true).await;
    assert!(work.asked(&p).is_empty());
    work.ends(&p, 0, |_| ()).await;
    after(&p, &ctx, 300, true).await;
    assert_eq!(work.asked(&p).len(), 1);
}

#[tokio::test]
async fn an_older_ask_is_asked_again_while_state_shows_a_newer_one() {
    for work in WORKS {
        for newer in WORKS {
            let (p, _, ctx, _a) = answered(&work, runs(&work, 2)).await;
            play(&ctx, &work.ends(&p, 0, |_| ()).await).await;
            // The newer one goes to the controller, and stays the wait shown.
            let edit = |m: &mut Message| {
                second(m);
                invalid(m);
            };
            play(&ctx, &newer.ends(&p, 1, edit).await).await;
            revise(
                &p,
                "bridge.host-a",
                "doc.bridge.seat.worker.impl.demo.12",
                |r| {
                    r["asks"] = json!([{"id":"ask-1","kind":work.kind()},{"id":"ask-2","kind":newer.kind()}]);
                },
            )
            .await;
            after(&p, &ctx, 60, true).await;
            let sent = work.asked(&p);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].body, json!({"id":work.id(0)}));
            let looks = wakes(&p).len();
            after(&p, &ctx, 86_400, false).await;
            assert_eq!((work.asked(&p).len(), wakes(&p).len()), (1, looks));
            assert_eq!(told(&p).len(), 1);
        }
    }
}

#[tokio::test]
async fn an_assign_ends_the_saved_retry_while_the_worker_waits_on_a_new_ask() {
    for work in WORKS {
        let (mut p, unit, ctx, a) = answered(&work, runs(&work, 2)).await;
        let card = "doc.bridge.seat.worker.impl.demo.12";
        revise(&p, "bridge.host-a", card, |r| {
            r["asks"] = json!([{"id":"ask-1","kind":work.kind(),
                "ref":work.id(0)}]);
        })
        .await;
        play(&ctx, &work.ends(&p, 0, |_| ()).await).await;

        // The started example admits an assign. The bridge removes A and
        // the new turn records B before the coordinator takes the due wake.
        let assigned = turn(&p, "started", "assigned", |_| ());
        assert_eq!(assigned.body["notes"][0]["kind"], "assign");
        play(&ctx, &assigned).await;
        revise(&p, "bridge.host-a", card, |r| {
            r["asks"] = json!([{"id":"ask-2","kind":work.kind(),
                "ref":work.id(1)}]);
        })
        .await;
        play(&ctx, &work.ends(&p, 1, second).await).await;

        after(&p, &ctx, 60, true).await;
        play(&ctx, wakes(&p).last().unwrap()).await;
        let sent = work.asked(&p);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].body, json!({"id":work.id(1)}));
        assert!(told(&p).is_empty());
        assert!(a.findings().is_empty(), "{:?}", a.findings());
        assert!(p.check_published(&unit).is_empty());
        assert!(p.refused_reads(&unit).is_empty());
    }
}

#[tokio::test]
async fn an_assign_ends_a_retry_before_state_folds_the_assignment() {
    for work in WORKS {
        let (p, _, ctx, _a) = answered(&work, runs(&work, 1)).await;
        let stopped = work.ends(&p, 0, |_| ()).await;
        play(&ctx, &stopped).await;
        revise(
            &p,
            "bridge.host-a",
            "doc.bridge.seat.worker.impl.demo.12",
            |r| {
                r["asks"] = json!([]);
            },
        )
        .await;

        after(&p, &ctx, 60, true).await;
        play(&ctx, wakes(&p).last().unwrap()).await;
        assert!(work.asked(&p).is_empty());
        assert!(told(&p).is_empty());
    }
}

#[tokio::test]
async fn a_test_retry_stands_after_its_predecessor_reports_not_run() {
    let work = Work { test: true };
    for (old, retry, late) in [
        ("20261220-100100-ab0007", "20261220-100200-ef0008", false),
        ("20261220-100100-ab0007", "20261220-100200-ef0008", true),
        ("20261220-100100-ab0007", "20261220-100100-ef0008", false),
        ("20261220-100100-ef0008", "20261220-100100-ab0007", false),
    ] {
        let (p, _, ctx, a) = answered(&work, runs(&work, 2)).await;
        work.record(&p, old, None).await;
        work.record(&p, retry, Some(old)).await;
        let mut events = Vec::new();
        for (n, id) in if late {
            [(1, retry), (0, old)]
        } else {
            [(0, old), (1, retry)]
        } {
            events.push(
                work.ends(&p, n, |m| {
                    m.body["id"] = json!(id);
                    if n == 1 {
                        m.body["retry_of"] = json!(old);
                    }
                })
                .await,
            );
        }
        shows(
            &p,
            events[1].place.seq,
            Some(json!({
                "on":"test","since":"20261220T100000Z","ask":"ask-1",
                "result":"not-run","reason":"tester restarted","run_id":retry
            })),
        )
        .await;
        for event in &events {
            play(&ctx, event).await;
        }
        after(&p, &ctx, 60, true).await;
        play(&ctx, wakes(&p).last().unwrap()).await;
        let sent = work.asked(&p);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].body, json!({"id":retry}));
        assert!(told(&p).is_empty());
        assert!(a.findings().is_empty(), "{:?}", a.findings());
    }
}

#[tokio::test]
async fn the_latest_test_retry_survives_a_delayed_ancestor_and_legacy_row() {
    let work = Work { test: true };
    for (ids, legacy) in [
        (
            [
                "20261220-100100-ab0007",
                "20261220-100200-ab0008",
                "20261220-100300-ab0009",
            ],
            false,
        ),
        (
            [
                "20261220-100100-ab0007",
                "20261220-100100-ab0008",
                "20261220-100100-ab0009",
            ],
            false,
        ),
        (
            [
                "20261220-100100-ab0007",
                "20261220-100100-ab0008",
                "20261220-100100-ab0009",
            ],
            true,
        ),
    ] {
        let (p, _, ctx, _a) = answered(&work, runs(&work, 3)).await;
        for (n, id) in ids.into_iter().enumerate() {
            work.record(&p, id, n.checked_sub(1).map(|old| ids[old]))
                .await;
        }
        for n in [1usize, 2] {
            let event = work
                .ends(&p, n, |m| {
                    m.body["id"] = json!(ids[n]);
                    m.body["retry_of"] = json!(ids[n - 1]);
                })
                .await;
            play(&ctx, &event).await;
        }
        if legacy {
            revise(&p, "coordinator", "doc.coordinator.pool", |doc| {
                let row = doc["row"]["reruns"][0].as_object_mut().unwrap();
                assert_eq!(row.remove("retry_of"), Some(json!(ids[1])));
            })
            .await;
        }
        let late = work.ends(&p, 0, |m| m.body["id"] = json!(ids[0])).await;
        shows(
            &p,
            late.place.seq,
            Some(json!({
                "on":"test","since":"20261220T100000Z","ask":"ask-1",
                "result":"not-run","reason":"tester restarted","run_id":ids[2]
            })),
        )
        .await;
        play(&ctx, &late).await;
        after(&p, &ctx, 60, true).await;
        play(&ctx, wakes(&p).last().unwrap()).await;
        let sent = work.asked(&p);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].body, json!({"id":ids[2]}));
        assert!(told(&p).is_empty());
    }
}

#[tokio::test]
async fn exhaustion_waits_for_state_unless_the_bridge_has_ended_the_ask() {
    for work in WORKS {
        for cleared in [false, true] {
            let (p, _, ctx) = coding().await;
            allow(&p, 0).await;
            let stopped = work.ends(&p, 0, |_| ()).await;
            shows(&p, stopped.place.seq - 1, None).await;
            revise(
                &p,
                "bridge.host-a",
                "doc.bridge.seat.worker.impl.demo.12",
                |r| {
                    r["asks"] = if cleared {
                        json!([])
                    } else {
                        json!([{"id":"ask-1","kind":work.kind()}])
                    };
                },
            )
            .await;
            play(&ctx, &stopped).await;
            assert!(told(&p).is_empty());

            work.ends(&p, 0, |_| ()).await;
            after(&p, &ctx, 300, !cleared).await;
            assert_eq!(told(&p).len(), usize::from(!cleared));
            assert!(work.asked(&p).is_empty());
        }
    }
}

#[tokio::test]
async fn a_running_test_retry_in_the_same_second_suppresses_the_predecessor() {
    let work = Work { test: true };
    let (p, _, ctx, _a) = answered(&work, runs(&work, 2)).await;
    let old = work.id(0);
    play(&ctx, &work.ends(&p, 0, |_| ()).await).await;
    work.record(&p, "20261220-100100-ef0008", Some(&old)).await;
    after(&p, &ctx, 60, true).await;
    assert!(work.asked(&p).is_empty());
    assert!(told(&p).is_empty());
}

#[tokio::test]
async fn exhaustion_tells_the_controller_only_if_the_work_still_needs_a_retry() {
    for work in WORKS {
        for replaced in [false, true] {
            let (p, _, ctx) = coding().await;
            allow(&p, 0).await;
            let stopped = work.ends(&p, 0, |_| ()).await;
            if replaced {
                work.by_hand(&p, 1).await;
            }
            for _ in 0..2 {
                play(&ctx, &stopped).await;
            }
            assert!(work.asked(&p).is_empty());
            assert_eq!(told(&p).len(), usize::from(!replaced));
        }
    }
}

#[tokio::test]
async fn an_older_ask_with_newer_work_is_left_alone_behind_a_newer_one() {
    // A newer build of the same ask also replaces a test run.
    for (test, by) in [(false, false), (true, true), (true, false)] {
        let work = Work { test };
        let (p, _, ctx, _a) = answered(&work, runs(&work, 1)).await;
        play(&ctx, &work.ends(&p, 0, |_| ()).await).await;
        let edit = |m: &mut Message| {
            second(m);
            invalid(m);
        };
        play(&ctx, &work.ends(&p, 1, edit).await).await;
        Work { test: by }.by_hand(&p, 2).await;
        after(&p, &ctx, 60, true).await;
        after(&p, &ctx, 86_400, false).await;
        assert!(work.asked(&p).is_empty(), "{test} {by}");
    }
}

#[tokio::test]
async fn tries_that_start_after_the_wait_for_a_reply_are_counted() {
    for work in WORKS {
        // The new record is seen first, or the event that it was not run.
        for seen in [false, true] {
            let (p, _, ctx) = coding().await;
            play(&ctx, &work.ends(&p, 0, |_| ()).await).await;
            for n in 0..3 {
                // A silent producer also holds back the next request.
                unanswered(&work, &p, &ctx, if n == 0 { 60 } else { 300 }).await;
                work.by_hand(&p, n + 1).await;
                if seen {
                    after(&p, &ctx, 300, true).await;
                }
                assert!(told(&p).is_empty());
                play(&ctx, &work.ends(&p, n + 1, |_| ()).await).await;
            }
            after(&p, &ctx, 86_400, false).await;
            let said = told(&p);
            assert_eq!((said.len(), work.asked(&p).len()), (1, 3), "{seen}");
            assert!(reason(&said[0]).contains("again 3 times"));
        }
    }
}

const REFUSAL: &str = "checks change refuses the change: it touches units/demo and design";

/// The builder refuses the change of a Ready.
pub(super) fn unfit(m: &mut Message) {
    m.body["status"] = json!("not-run");
    m.body["not_run_cause"] = json!("invalid-request");
    m.body["reason"] = json!(REFUSAL);
}

/// The same for a Ready of another ask.
fn unfit_of(n: usize) -> impl FnOnce(&mut Message) {
    move |m| {
        m.env.about.as_mut().unwrap().ask = Some(format!("ask-{n}"));
        unfit(m);
    }
}

/// Its implementor alone is told, once for each refused Ready.
fn back(p: &Player, times: usize) {
    let steps = decisions(p, "assign");
    assert_eq!((all(p, "note.assign").len(), steps.len()), (times, times));
    assert!(steps.iter().all(|m| m.body["rule"] == "build-refused"));
    assert!(decisions(p, "escalate").is_empty());
}

#[tokio::test]
async fn a_ready_refused_for_its_change_goes_back_to_its_worker() {
    let work = Work { test: false };
    let (mut p, unit, ctx, _a) = answered(&work, runs(&work, 1)).await;
    let first = work.ends(&p, 0, unfit).await;
    for _ in 0..2 {
        play(&ctx, &first).await;
        back(&p, 1);
    }
    let note = all(&p, "note.assign").remove(0);
    assert_eq!(json!(note.env.recipient()), worker().unwrap());
    let text = note.body["text"].as_str().unwrap();
    for part in [REFUSAL, &work.id(0), "demo#12", "new Ready"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    let step = decisions(&p, "assign").remove(0);
    assert_eq!(step.body["trigger"], first.place.seq);
    assert_eq!(step.body["worker"], worker().unwrap());
    assert_eq!(step.body["note"]["id"], note.env.id);
    // The next Ready is another ask, and is refused as well.
    over(&p, &note).await;
    let edit = |m: &mut Message| {
        second(m);
        unfit(m);
    };
    play(&ctx, &work.ends(&p, 1, edit).await).await;
    back(&p, 2);
    after(&p, &ctx, 86_400, false).await;
    back(&p, 2);
    assert!(work.asked(&p).is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// The bridge may hold the answer behind the refused build. The end of the
/// question sends the refusal, whatever the bridge holds.
#[tokio::test]
async fn a_refused_ready_goes_back_only_once_the_owner_has_answered() {
    use crate::question::{answer, ask, over};
    let work = Work { test: false };
    let (mut p, unit, ctx) = coding().await;
    ask(&p, "q-0123abcd", Some("demo#12")).await;
    let refused = work.ends(&p, 0, unfit).await;
    for _ in 0..2 {
        play(&ctx, &refused).await;
        back(&p, 0);
    }
    answer(&p, "q-0123abcd", "answered").await;
    let wake = over(&p, &ctx, 1).await;
    for _ in 0..2 {
        play(&ctx, &wake).await;
        back(&p, 1);
    }
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// The refusal cannot be judged yet. It is done with all the same, so it holds
/// back no event after it, and is not lost.
#[tokio::test]
async fn a_refused_ready_outlives_a_bad_seat_document() {
    let work = Work { test: false };
    let (mut p, unit, ctx) = coding().await;
    let mut good = Value::Null;
    revise(&p, "bridge.host-a", IMPL, |d| {
        good = std::mem::replace(&mut d["bindings"], json!("none"));
    })
    .await;
    let refused = work.ends(&p, 0, unfit).await;
    for _ in 0..2 {
        play(&ctx, &refused).await;
        back(&p, 0);
    }
    assert_eq!(open_binds(&ctx).await.0, Level::Warn);

    revise(&p, "bridge.host-a", IMPL, |d| d["bindings"] = good).await;
    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 1).await.remove(0);
    for m in [&due, &due, &refused] {
        play(&ctx, m).await;
        back(&p, 1);
    }
    assert_eq!(open_binds(&ctx).await.0, Level::Ok);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_refused_ready_waits_for_the_end_of_the_turn_that_asked() {
    let work = Work { test: false };
    let (p, _, ctx) = coding().await;
    revise(&p, "bridge.host-a", IMPL, |d| {
        d["turn"] = json!({"id":"20261220T100000Z-host-a-one","binding":1,
            "started_at":"20261220T100000Z","notes":[],"end_id":"one-end"});
    })
    .await;
    play(&ctx, &work.ends(&p, 0, unfit).await).await;
    back(&p, 0);
    revise(&p, "bridge.host-a", IMPL, |d| {
        d.as_object_mut().unwrap().remove("turn");
    })
    .await;
    play(&ctx, &turn(&p, "ended", "one", |_| ())).await;
    back(&p, 1);
}

/// The bridge shows the implementor in this turn, or in none.
async fn in_turn(p: &Player, id: Option<&str>) {
    revise(p, "bridge.host-a", IMPL, |d| match id {
        Some(id) => {
            d["turn"] = json!({"id":format!("20261220T100000Z-host-a-{id}"),"binding":1,
                "started_at":"20261220T100000Z","notes":[],"end_id":format!("{id}-end")});
        }
        None => {
            d.as_object_mut().unwrap().remove("turn");
        }
    })
    .await;
}

/// An assign that waited behind the build starts its turn at the refusal.
#[tokio::test]
async fn a_refused_ready_outlasts_a_turn_that_another_note_started() {
    let work = Work { test: false };
    for newer in [false, true] {
        let (p, _, ctx) = coding().await;
        in_turn(&p, Some("other")).await;
        play(&ctx, &work.ends(&p, 0, unfit).await).await;
        let started = turn(&p, "started", "other", |_| ());
        assert!(!started.body["notes"].as_array().unwrap().is_empty());
        play(&ctx, &started).await;
        back(&p, 0);
        in_turn(&p, None).await;
        if newer {
            // That turn asked for a Ready of its own.
            let asked = json!([{"id":"ask-2","kind":"build","ref":work.id(1),
                "purpose":"ready","expected":"release"}]);
            revise(&p, "bridge.host-a", IMPL, |d| d["asks"] = asked).await;
        }
        let end = turn(&p, "ended", "other-end", |m| {
            m.body["id"] = started.body["id"].clone();
        });
        for _ in 0..2 {
            play(&ctx, &end).await;
            back(&p, usize::from(!newer));
        }
    }
}

/// The other note's turn leaves a request or a refused commit of its own. Each
/// goes out, and one does not take the other's place.
#[tokio::test]
async fn a_refused_ready_follows_what_the_turn_before_it_left() {
    let work = Work { test: false };
    for (how, rule) in [
        ("failed", "failed-turn-again"),
        ("quota", "allowance-spent"),
        ("commit", "commit-refused"),
    ] {
        let (p, unit, ctx) = writing(&["claude-a", "claude-b"]).await;
        let answering = p.answer_requests(&unit).await;
        in_turn(&p, Some("other")).await;
        play(&ctx, &work.ends(&p, 0, unfit).await).await;
        play(&ctx, &turn(&p, "started", "other", |_| ())).await;
        in_turn(&p, None).await;
        let left = match how {
            "failed" => failed(&p, "other-end", |_| ()),
            "quota" => author_ran_out(&p),
            _ => {
                let mut m = event("roles/evt.roles.blocked.v1.examples/ok/commit-refused", 0);
                m.env.id = "refused-other".into();
                m.env.seat = None;
                let seat: Seat = serde_json::from_value(worker().unwrap()).unwrap();
                m.env.seat_parts = Some(seat.into());
                m.body["commit_refused"]["turn"] = json!("20261220T100000Z-host-a-other");
                inject(&p, &mut m);
                m
            }
        };
        let sent = || {
            let mut all_sent = all(&p, "note.assign");
            all_sent.extend(all(&p, "note.sendback"));
            all_sent
        };
        let ruled = |rule: &str| {
            let mut steps = decisions(&p, "assign");
            steps.extend(decisions(&p, "sendback"));
            steps.retain(|m| m.body["rule"] == rule);
            steps.len()
        };
        for _ in 0..2 {
            play(&ctx, &left).await;
            assert_eq!((ruled(rule), ruled("build-refused")), (1, 0), "{how}");
            assert_eq!(sent().len(), 1, "{how}");
        }
        over(&p, &sent()[0]).await;
        let clean = turn(&p, "ended", "clean-1", |_| ());
        for _ in 0..2 {
            play(&ctx, &clean).await;
            assert_eq!((ruled(rule), ruled("build-refused")), (1, 1), "{how}");
            assert_eq!(sent().len(), 2, "{how}");
        }
        let last = all(&p, "note.assign").pop().unwrap();
        assert!(last.body["text"].as_str().unwrap().contains(REFUSAL));
        assert!(decisions(&p, "escalate").is_empty(), "{how}");
        assert!(answering.findings().is_empty(), "{how}");
    }
}

/// The builder's own check can be broken, which no worker mends.
#[tokio::test]
async fn the_third_refused_ready_in_a_row_goes_to_the_controller() {
    let work = Work { test: false };
    for passes in [false, true] {
        let (mut p, unit, ctx) = coding().await;
        for n in 0..3 {
            if let Some(note) = all(&p, "note.assign").pop() {
                over(&p, &note).await;
            }
            if passes && n == 2 {
                let mut m = ready(0, HEAD, None);
                inject(&p, &mut m);
                play(&ctx, &m).await;
            }
            let edit = |m: &mut Message| {
                m.env.about.as_mut().unwrap().ask = Some(format!("ask-{n}"));
                unfit(m);
            };
            let m = work.ends(&p, n, edit).await;
            for _ in 0..2 {
                play(&ctx, &m).await;
            }
        }
        if passes {
            back(&p, 3);
            continue;
        }
        assert_eq!(all(&p, "note.assign").len(), 2);
        let said = told(&p);
        assert_eq!(said.len(), 1);
        for part in ["3 times in a row", REFUSAL, &work.id(2)] {
            assert!(reason(&said[0]).contains(part), "{}", reason(&said[0]));
        }
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// A Ready of a later EVT passed since, below the place of the last refusal or
/// right before it, so that the next one is the first in a row.
#[tokio::test]
async fn a_ready_of_a_later_evt_starts_the_count_of_refused_ones_anew() {
    use super::super::landing::restored::{remake, unmark};
    let work = Work { test: false };
    for case in 0..4 {
        let (lower, marked) = (case < 2, case % 2 == 0);
        let (p, _, ctx) = coding().await;
        upgrade(&p, 60);
        let mut last = 0;
        for n in 0..2 {
            let m = work.ends(&p, n, unfit_of(n)).await;
            last = m.place.seq;
            play(&ctx, &m).await;
            back(&p, n + 1);
            over(&p, all(&p, "note.assign").last().unwrap()).await;
        }
        if !marked {
            unmark(&ctx).await;
        }
        remake(&p);
        upgrade(&p, if lower { 20 } else { last - 3 });
        let mut passed = ready(0, HEAD, None);
        passed.env.id = "ready-passed".into();
        inject(&p, &mut passed);
        let next = work.ends(&p, 2, unfit_of(2)).await;
        assert_eq!(next.place.seq == last, !lower);
        for m in [&passed, &next, &next] {
            play(&ctx, m).await;
        }
        // The decisions of the EVT before have gone with it, and no note has.
        let notes = all(&p, "note.assign");
        assert_eq!(notes.len(), 3, "{lower} {marked}");
        let ids: BTreeSet<_> = notes.iter().map(|m| &m.env.id).collect();
        assert_eq!(ids.len(), 3);
        assert_eq!(decisions(&p, "assign").len(), 1, "{lower} {marked}");
        assert!(told(&p).is_empty(), "{lower} {marked}");
    }
}

/// The refusal of another ask is late: a newer one has gone to the worker.
#[tokio::test]
async fn a_late_refusal_of_another_ask_neither_counts_nor_replaces_a_newer_one() {
    let work = Work { test: false };
    let (p, _, ctx) = coding().await;
    let mut refused = Vec::new();
    for n in 0..3 {
        refused.push(work.ends(&p, n, unfit_of(n)).await);
    }
    for (n, times, newest) in [(0, 1, 0), (2, 2, 2), (1, 2, 2), (1, 2, 2)] {
        play(&ctx, &refused[n]).await;
        back(&p, times);
        let last = all(&p, "note.assign").pop().unwrap();
        let text = last.body["text"].as_str().unwrap();
        assert!(text.contains(&work.id(newest)), "{n}: {text}");
        if n != 1 {
            over(&p, &last).await;
        }
    }
    assert!(told(&p).is_empty());
}

/// NOTES keeps the first of two notes to the controller, each of the third
/// refusal in a row and at one place.
#[tokio::test]
async fn the_controller_is_told_of_the_same_place_in_each_evt() {
    use super::super::landing::restored::remake;
    let work = Work { test: false };
    let (p, _, ctx) = coding().await;
    let mut place = 0;
    for round in 0..2 {
        upgrade(&p, 20);
        if round == 1 {
            let mut passed = ready(0, HEAD, None);
            passed.env.id = "ready-passed".into();
            inject(&p, &mut passed);
            play(&ctx, &passed).await;
        }
        for n in 0..3 {
            if n == 2 {
                upgrade(&p, if round == 0 { 80 } else { place - 2 });
            }
            let edit = |m: &mut Message| {
                unfit(m);
                m.body["id"] = json!(format!("2026122{round}-10010{n}-ab0007"));
                m.env.about.as_mut().unwrap().ask = Some(format!("ask-{round}-{n}"));
            };
            let m = work.ends(&p, n, edit).await;
            for _ in 0..2 {
                play(&ctx, &m).await;
            }
            if n < 2 {
                over(&p, all(&p, "note.assign").last().unwrap()).await;
            } else if round == 0 {
                place = m.place.seq;
            } else {
                assert_eq!(m.place.seq, place);
            }
        }
        assert_eq!(told(&p).len(), 1, "{round}");
        let notes = all(&p, "note.escalate");
        assert_eq!(notes.len(), round + 1);
        let ids: BTreeSet<_> = notes.iter().map(|m| &m.env.id).collect();
        assert_eq!(ids.len(), round + 1);
        remake(&p);
    }
}

/// The refusal still waits for the end of a turn as the next Ready passes.
#[tokio::test]
async fn a_ready_of_a_later_evt_takes_back_a_kept_refusal() {
    use super::super::landing::restored::{remake, unmark};
    let work = Work { test: false };
    for marked in [true, false] {
        let (p, _, ctx) = coding().await;
        upgrade(&p, 60);
        in_turn(&p, Some("one")).await;
        play(&ctx, &work.ends(&p, 0, unfit).await).await;
        back(&p, 0);
        if !marked {
            unmark(&ctx).await;
        }
        remake(&p);
        upgrade(&p, 20);
        let mut passed = ready(0, HEAD, None);
        passed.env.id = "ready-passed".into();
        inject(&p, &mut passed);
        play(&ctx, &passed).await;
        in_turn(&p, None).await;
        play(&ctx, &turn(&p, "ended", "one", |_| ())).await;
        back(&p, 0);
    }
}

#[tokio::test]
async fn a_cut_at_any_write_tells_of_a_refused_ready_once() {
    let work = Work { test: false };
    for (point, after) in [
        ("doc.coordinator.pool", 0),
        ("doc.coordinator.pool", 1),
        ("assign-inbox", 0),
        ("assign-inbox-ack", 0),
        ("evt.coordinator.decision", 0),
    ] {
        let (p, _, ctx) = coding().await;
        let m = work.ends(&p, 0, unfit).await;
        stopped(&p, &ctx, &m, point, after).await;
        for _ in 0..2 {
            play(&ctx, &m).await;
        }
        back(&p, 1);
    }
}

#[tokio::test]
async fn an_invalid_or_a_refused_request_goes_to_the_controller_at_once() {
    for work in WORKS {
        for ask in [true, false] {
            let (p, _, ctx, _a) = answered(&work, runs(&work, 1)).await;
            let edit = |m: &mut Message| {
                if ask {
                    invalid(m);
                } else {
                    m.env.about.as_mut().unwrap().ask = None;
                }
            };
            let m = work.ends(&p, 0, edit).await;
            for _ in 0..2 {
                play(&ctx, &m).await;
            }
            assert_eq!((told(&p).len(), work.asked(&p).len()), (1, 0));
            assert!(all(&p, "note.assign").is_empty());
        }
        let (mut p, unit, ctx, _a) = answered(&work, Reply::refused("no such work")).await;
        play(&ctx, &work.ends(&p, 0, |_| ()).await).await;
        after(&p, &ctx, 60, true).await;
        after(&p, &ctx, 86_400, false).await;
        let said = told(&p);
        assert_eq!((said.len(), work.asked(&p).len()), (1, 1));
        assert!(reason(&said[0]).contains("refused to run it again (no such work)"));
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_silent_producer_is_asked_again_under_the_same_id() {
    let work = Work { test: false };
    let (mut p, unit, ctx) = coding().await;
    play(&ctx, &work.ends(&p, 0, |_| ()).await).await;
    unanswered(&work, &p, &ctx, 60).await;
    let d = played(false);
    let health = async || {
        let mut checks = d.checks(&ctx).await;
        checks.retain(|c| c.name == "run-asks");
        checks.pop().unwrap().level
    };
    assert_eq!(health().await, Level::Warn);
    p.fixtures = p.fixtures.reply(work.contract(), runs(&work, 1));
    let _a = p.answer_requests(&unit).await;
    after(&p, &ctx, 300, true).await;
    let ids: BTreeSet<_> = work.asked(&p).into_iter().map(|m| m.env.id).collect();
    assert_eq!(ids, BTreeSet::from([format!("again-{}", work.id(0))]));
    assert_eq!(health().await, Level::Ok);
    assert!(told(&p).is_empty());
}

pub(super) async fn allow(p: &Player, tries: usize) {
    revise(p, "rules", "doc.rules.rules", |r| {
        r["stall_limits"]["not_run_tries"] = json!(tries);
    })
    .await;
}

#[tokio::test]
async fn a_try_that_the_rules_take_back_during_the_wait_is_not_sent() {
    for work in WORKS {
        let (mut p, unit, ctx, _a) = answered(&work, runs(&work, 1)).await;
        allow(&p, 1).await;
        let m = work.ends(&p, 0, |_| ()).await;
        play(&ctx, &m).await;
        allow(&p, 0).await;
        after(&p, &ctx, 59, false).await;
        assert!(told(&p).is_empty());
        after(&p, &ctx, 1, true).await;
        // The controller has it now, also if the rules allow more again.
        allow(&p, 3).await;
        play(&ctx, &m).await;
        after(&p, &ctx, 86_400, false).await;
        let said = told(&p);
        assert_eq!((said.len(), work.asked(&p).len()), (1, 0));
        assert_eq!(said[0].body["to"], "controller");
        for part in ["no try is left", &work.id(0)] {
            assert!(reason(&said[0]).contains(part), "{}", reason(&said[0]));
        }
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_request_that_is_out_is_settled_after_the_rules_allow_no_try() {
    for work in WORKS {
        let (mut p, unit, ctx) = coding().await;
        allow(&p, 1).await;
        play(&ctx, &work.ends(&p, 0, |_| ()).await).await;
        unanswered(&work, &p, &ctx, 60).await;
        allow(&p, 0).await;
        p.fixtures = p.fixtures.reply(work.contract(), runs(&work, 1));
        let _a = p.answer_requests(&unit).await;
        after(&p, &ctx, 300, true).await;
        let ids: BTreeSet<_> = work.asked(&p).into_iter().map(|m| m.env.id).collect();
        assert_eq!(ids, BTreeSet::from([format!("again-{}", work.id(0))]));
        // It has the answer, so nothing is listed any more.
        let doc = ctx.hub.doc_get("doc.coordinator.reruns").await.unwrap();
        assert_eq!(doc.unwrap().value["asks"], json!([]));
        assert!(told(&p).is_empty());
    }
}

#[tokio::test]
async fn a_cut_at_each_write_starts_one_new_run() {
    let work = Work { test: true };
    let mut cuts = 0;
    for point in [
        "doc.coordinator.pool",
        "doc.coordinator.reruns",
        "req.tester.again",
    ] {
        for due in [false, true] {
            for n in 0.. {
                let (p, _, ctx, _a) = answered(&work, runs(&work, 1)).await;
                let mut m = work.ends(&p, 0, |_| ()).await;
                if due {
                    play(&ctx, &m).await;
                    p.clock.advance(chrono::Duration::seconds(60));
                    m = passing(&p);
                }
                p.hub.cut(point, n);
                if played(false).handle(&ctx, &m).await == Handled::Done {
                    break;
                }
                cuts += 1;
                play(&ctx, &m).await;
                let ids: BTreeSet<_> = work.asked(&p).into_iter().map(|m| m.env.id).collect();
                assert_eq!(ids.len(), usize::from(due), "{point} {n}");
                if !due {
                    after(&p, &ctx, 60, true).await;
                    assert_eq!(work.asked(&p).len(), 1, "{point} {n}");
                }
                assert!(told(&p).is_empty());
            }
        }
    }
    assert!(cuts >= 4, "{cuts}");
}

#[tokio::test]
async fn the_end_of_the_task_and_others_work_ask_for_nothing() {
    for work in WORKS {
        let (p, _, ctx, _a) = answered(&work, runs(&work, 1)).await;
        for (n, parts) in [
            json!({"kind":"topic","name":"arch","repo":"demo","issue":12}),
            Value::Null,
        ]
        .into_iter()
        .enumerate()
        {
            let m = work
                .ends(&p, n, |m| {
                    if parts.is_null() {
                        m.body.as_object_mut().unwrap().remove("notify_parts");
                    } else {
                        m.body["notify_parts"] = parts;
                    }
                })
                .await;
            play(&ctx, &m).await;
        }
        assert!(
            ctx.hub
                .doc_get("doc.coordinator.reruns")
                .await
                .unwrap()
                .is_none()
        );
        play(&ctx, &work.ends(&p, 2, |_| ()).await).await;
        let listed = async || {
            let doc = ctx.hub.doc_get("doc.coordinator.reruns").await.unwrap();
            doc.unwrap().value["asks"].as_array().unwrap().len()
        };
        assert_eq!(listed().await, 1);
        close(&p, &ctx).await;
        assert_eq!(listed().await, 0);
        after(&p, &ctx, 86_400, false).await;
        assert!(work.asked(&p).is_empty());
        assert!(told(&p).is_empty());

        // Another sender cannot say it.
        let mut m = work.ends(&p, 3, |_| ()).await;
        m.env.sender = "forge".into();
        let outcome = played(false).handle(&ctx, &m).await;
        assert!(matches!(outcome, Handled::Refused(_)), "{outcome:?}");
    }
}

/// The settings only follow the repository (#3110).
#[tokio::test]
async fn work_that_was_not_run_waits_while_its_repository_is_followed() {
    for work in WORKS {
        let (p, _, ctx, a) = answered(&work, runs(&work, 1)).await;
        let m = work.ends(&p, 0, |_| ()).await;
        assert_eq!(follows().handle(&ctx, &m).await, Handled::Done);
        p.clock.advance(chrono::Duration::seconds(60));
        let changed = offer(&p, "rules-1");
        assert_eq!(follows().handle(&ctx, &changed).await, Handled::Done);
        assert!(work.asked(&p).is_empty());

        play(&ctx, &offer(&p, "rules-2")).await;
        assert_eq!(work.asked(&p).len(), 1);
        assert!(a.findings().is_empty(), "{:?}", a.findings());
    }
}

#[tokio::test]
async fn due_retries_skip_unrelated_attempts() {
    use crate::review::routing::{
        altered::{counted, looks},
        sendbacks::tested::{build, run_doc},
    };
    let work = Work { test: true };
    let late = Reply::refused("late: received after its until");
    let (p, _, ctx, _a) = answered(&work, late).await;
    let unrelated = work.id(2);
    build(&p, &unrelated, |b| {
        b["asked"]["request"]["env"]["id"] = json!("other")
    })
    .await;
    run_doc(&p, &unrelated, |r| {
        r["asked"]["event"]["ask"] = json!("other")
    })
    .await;
    play(&ctx, &work.ends(&p, 0, |_| ()).await).await;
    let (counting, calls) = counted(&ctx);
    let d = played(false);
    let prefixes = ["doc.builder.build.", "doc.tester.run."];
    // The first lookup populates both holds. The second uses those same
    // snapshots. Each try checks freshness before and after its intent.
    for (seconds, opened) in [(60, 1), (300, 0)] {
        p.clock.advance(chrono::Duration::seconds(seconds));
        let m = passing(&p);
        let (done, refreshes) = looks(&p, prefixes, d.handle(&counting, &m)).await;
        assert_eq!(done, Handled::Done);
        assert_eq!(refreshes, [2, 2]);
        let calls = std::mem::take(&mut *calls.lock().unwrap());
        for prefix in prefixes {
            let hold = format!("doc_hold {prefix}");
            assert_eq!(calls.iter().filter(|c| **c == hold).count(), opened);
            assert!(!calls.contains(&format!("doc_keys {prefix}")));
            assert!(!calls.contains(&format!("doc_get {prefix}{unrelated}")));
        }
    }
    stalled(run_health(&ctx).await, "late");
}

#[tokio::test]
async fn a_missing_seat_fold_is_visible_until_the_retry_can_run() {
    let work = Work { test: true };
    let (p, _, ctx, _a) = answered(&work, runs(&work, 1)).await;
    let m = work.ends(&p, 0, |_| ()).await;
    shows(&p, m.place.seq - 1, None).await;
    play(&ctx, &m).await;
    after(&p, &ctx, 60, true).await;
    after(&p, &ctx, 300, true).await;
    assert!(work.asked(&p).is_empty());
    let check = run_health(&ctx).await;
    work.ends(&p, 0, |_| ()).await;
    after(&p, &ctx, 300, true).await;
    assert_eq!(work.asked(&p).len(), 1);
    assert_eq!(run_health(&ctx).await.0, Level::Ok);
    stalled(check, "fold");
}

async fn run_health(ctx: &Ctx) -> (Level, String) {
    let check = played(false)
        .checks(ctx)
        .await
        .into_iter()
        .find(|c| c.name == "run-asks")
        .unwrap();
    (check.level, check.detail)
}

fn stalled((level, detail): (Level, String), cause: &str) {
    assert_eq!(level, Level::Warn, "{detail}");
    for word in ["demo#12", "300s", cause] {
        assert!(detail.contains(word), "{detail}");
    }
}

#[tokio::test]
async fn repeated_late_producer_replies_keep_the_request_and_show_the_wait() {
    let work = Work { test: false };
    let late = Reply::refused("late: received after its until");
    let (p, _, ctx, _a) = answered(&work, late).await;
    play(&ctx, &work.ends(&p, 0, |_| ()).await).await;
    after(&p, &ctx, 60, true).await;
    after(&p, &ctx, 300, true).await;
    let ids: Vec<_> = p
        .hub
        .sent_calls()
        .into_iter()
        .filter(|(s, _)| s.starts_with("req.builder.again"))
        .map(|(_, id)| id)
        .collect();
    assert_eq!(ids, vec![format!("again-{}", work.id(0)); 2]);
    assert!(told(&p).is_empty());
    stalled(run_health(&ctx).await, "late");
}

#[tokio::test]
async fn a_replacement_while_saving_the_retry_intent_stops_the_send() {
    let work = Work { test: false };
    let (p, _, ctx, _a) = answered(&work, runs(&work, 2)).await;
    allow(&p, 1).await;
    play(&ctx, &work.ends(&p, 0, |_| ()).await).await;
    let builder = p.connect(&p.identity("builder"));
    let id = work.id(1);
    let key = format!("doc.builder.build.{id}");
    let mut doc = example("builder/doc.builder.build.v2.examples/ok/ready-worker.json");
    doc["id"] = json!(id);
    doc["asked"]["request"]["env"]["id"] = json!("ask-1");
    let replacement = async move {
        builder.doc_create(&key, doc).await.unwrap();
    };
    let race = during(&ctx, saving_intent, Box::pin(replacement));
    after(&p, &race, 60, true).await;
    assert!(
        ctx.hub
            .doc_get(&format!("doc.builder.build.{id}"))
            .await
            .unwrap()
            .is_some()
    );
    assert!(work.asked(&p).is_empty());
    // The replacement did not run either. Its one allowed try remains.
    play(&ctx, &work.ends(&p, 1, |_| ()).await).await;
    after(&p, &ctx, 60, false).await;
    assert!(told(&p).is_empty());
    let tries = work.asked(&p);
    assert_eq!(tries.len(), 1);
    assert_eq!(tries[0].body["id"], id);
}

fn saving_intent(name: &str, pool: &Value) -> bool {
    name == "doc.coordinator.pool" && pool["row"]["reruns"][0]["sent"] == true
}

#[tokio::test]
async fn a_fold_lost_while_saving_the_intent_leaves_the_retry_subject_to_limits() {
    let work = Work { test: true };
    let (p, _, ctx, _a) = answered(&work, runs(&work, 1)).await;
    let event = work.ends(&p, 0, |_| ()).await;
    play(&ctx, &event).await;
    let state = p.connect("state");
    let mut seat = state.doc_get(SEAT).await.unwrap().unwrap();
    let visible = seat.value.clone();
    seat.value["folded"]["place"] = json!(event.place.seq - 1);
    let hide = async move {
        state
            .doc_update(SEAT, seat.value, seat.revision)
            .await
            .unwrap();
    };
    let race = during(&ctx, saving_intent, Box::pin(hide));
    after(&p, &race, 60, true).await;
    assert!(work.asked(&p).is_empty());
    allow(&p, 0).await;
    revise(&p, "state", SEAT, |seat| *seat = visible).await;
    after(&p, &ctx, 300, false).await;
    assert!(work.asked(&p).is_empty());
    assert_eq!(told(&p).len(), 1);
}

#[tokio::test]
async fn an_earlier_wake_does_not_hide_another_requests_late_replies() {
    let work = Work { test: false };
    let late = Reply::refused("late: received after its until");
    let (p, _, ctx, _a) = answered(&work, late).await;
    play(&ctx, &work.ends(&p, 0, |_| ()).await).await;
    after(&p, &ctx, 60, true).await;
    assert_eq!(run_health(&ctx).await.0, Level::Ok);
    p.clock.advance(chrono::Duration::seconds(300));
    play(&ctx, &work.ends(&p, 1, second).await).await;
    stalled(run_health(&ctx).await, "late");
    let timers = ctx
        .hub
        .doc_get("doc.coordinator.reruns")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        timers.value["asks"][0]["at"],
        json!(p.clock.now() + chrono::Duration::seconds(60))
    );
    after(&p, &ctx, 60, true).await;
    assert!(work.asked(&p).iter().any(|m| m.body["id"] == work.id(1)));
}
