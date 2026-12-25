//! `doc.notifier.report`, and the gate-speed report with its page, on the played clock.

use super::*;
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_notifier::{gate_speed, report, schema};

const SPEED: &str = "doc.notifier.gate-speed";

impl Fleet {
    /// With a gate-speed report of `demo`, at `minutes` after the clock's start.
    async fn timed(minutes: i64) -> Self {
        let mut fleet = Fleet::new(&[]).await;
        let settings = Settings {
            gate_speed: vec!["demo".into(), "tools".into()],
            ..settings()
        };
        fleet.live = Arc::new(Live::fixed(settings));
        fleet.after(minutes * 60);
        fleet
    }

    async fn tick(&self, id: &str, due: &str) {
        let body = json!({ "schedule": "gate-speed", "seq": 1, "due": due, "not_after": due });
        let about = About::default();
        self.publish("scheduler", "evt.scheduler.tick", id, about, body)
            .await;
    }

    async fn put(&self, unit: &str, name: &str, value: Value) {
        let hub = self.bus.connect(unit);
        match hub.doc_get(name).await.unwrap() {
            None => hub.doc_create(name, value).await.unwrap(),
            Some(doc) => hub.doc_update(name, value, doc.revision).await.unwrap(),
        };
    }

    /// A gate's build of `demo`, named by when it was asked: `HHMM` of the clock's first day.
    async fn build(&self, at: &str, platform: &str, status: &str, ended: &str, minutes: u64) {
        let id = format!("20261218-{at}00-000001");
        let mut value = json!({ "id": id, "repo": "demo", "platform": platform,
            "host": format!("{platform}-a"), "status": status, "purpose": "gate" });
        if !ended.is_empty() {
            value["ended_at"] = json!(format!("20261218T{ended}00Z"));
            value["wall_ms"] = json!(minutes * 60_000);
        }
        self.put("builder", &format!("doc.builder.build.{id}"), value)
            .await;
    }

    /// The release tests of the build that was asked at `built`.
    async fn tests(&self, at: &str, built: &str, platform: &str, ended: &str, minutes: u64) {
        let id = format!("20261218-{at}00-00000a");
        let value = json!({ "id": id, "repo": "demo", "platform": platform, "host": "tests-a",
            "status": "pass", "purpose": "gate", "kind": "release",
            "build": format!("20261218-{built}00-000001"),
            "ended_at": format!("20261218T{ended}00Z"), "wall_ms": minutes * 60_000 });
        self.put("tester", &format!("doc.tester.run.{id}"), value)
            .await;
    }

    /// The gate-speed record once it is reported up to `through` and its page, if any, is
    /// handed on.
    async fn reported(&self, through: &str) -> gate_speed::State {
        use futures::StreamExt;
        let mut writes = self.notifier().doc_watch(SPEED).await.unwrap();
        loop {
            let value = writes.next().await.unwrap().unwrap().value;
            let state: gate_speed::State = serde_json::from_value(value.clone()).unwrap();
            if value["through"] == through && state.lift.as_ref().is_none_or(|l| l.told) {
                return state;
            }
        }
    }

    async fn overridden(&self, unit: &str, id: &str, way: &str, item: &str, refused: bool) {
        let mut body = json!({ "request": format!("r-{id}"), "by": "operator", "way": way,
            "item": { "id": item }, "reason": "a test", "outcome": "done" });
        if refused {
            body["outcome"] = json!("refused");
            body["refusal"] = json!("it moved");
        }
        let kind = format!("evt.{unit}.override");
        self.publish(unit, &kind, id, About::default(), body).await;
    }

    async fn answered(&self, id: &str, ask: &str, body: Value) {
        let mut answer = json!({ "id": ask, "type": "answer" });
        for (field, value) in body.as_object().unwrap() {
            answer[field] = value.clone();
        }
        let about = About::default();
        self.publish("owner", "evt.owner.answer", id, about, answer)
            .await;
    }
}

/// v2's `live_gate_speed_recovers_the_outbox_and_replays_the_page_once` and
/// `a_gate_speed_page_waits_for_a_channel_and_checkpoints_without_resending`.
#[tokio::test]
async fn the_first_fast_hour_pages_the_owner_once() {
    let mut fleet = Fleet::timed(10 * 60 + 1).await;
    fleet.script.answers = Arc::new(Mutex::new([Some("HTTP 500")].into()));
    for platform in ["linux", "macos"] {
        let (built, tested) = match platform {
            "linux" => ("0910", "0940"),
            _ => ("0920", "0930"),
        };
        fleet.build(built, platform, "pass", "0929", 8).await;
        fleet.tests(tested, built, platform, "0950", 4).await;
    }
    let up = fleet.start().await;
    fleet.tick("tick-1", "20261218T100000Z").await;
    let title = "Freeze-lift test passed for demo on Linux and macOS for the hour ending \
                 20261218T100000Z";
    let page = fleet.attempts.recv().await.unwrap();
    assert_eq!(
        (page.title.as_str(), page.priority),
        (title, Priority::Urgent)
    );
    let item = fleet.settled("gate-speed-lift", "unsent", "HTTP 500").await;
    assert!(schema::accepts("doc.notifier.item.v1", &item));
    fleet.after(30);
    assert_eq!(fleet.attempts.recv().await.unwrap().title, title);
    fleet.settled("gate-speed-lift", "sent", "").await;
    let state = fleet.reported("20261218T100000Z").await;
    let body = &state.reports[0].body;
    assert!(body.contains("| demo | linux | 1 | 12.00 min |"), "{body}");
    assert!(body.contains("freeze-lift test passed"), "{body}");

    // Another fast hour, after a restart, sends no second page: the next is an escalation.
    up.stop().await;
    fleet.build("1010", "linux", "fail", "1020", 5).await;
    fleet.build("1015", "macos", "fail", "1020", 5).await;
    fleet.after(3600);
    let _up = fleet.start().await;
    fleet.tick("tick-2", "20261218T110000Z").await;
    let state = fleet.reported("20261218T110000Z").await;
    assert!(state.reports[1].body.contains("freeze-lift test passed"));
    fleet.decision("route-1", "escalate", "no route").await;
    let next = fleet.attempts.recv().await.unwrap().title;
    assert_eq!(next, "demo#12 needs a decision: no route");
}

/// v2's `an_inflight_terminal_cas_holds_the_cursor_until_the_page_can_be_reserved`. An hour
/// that waits holds back no urgent event.
#[tokio::test]
async fn a_running_gate_holds_its_hour_and_nothing_else() {
    let mut fleet = Fleet::timed(10 * 60 + 1).await;
    fleet.build("0950", "linux", "running", "", 0).await;
    let _up = fleet.start().await;
    fleet.tick("tick-1", "20261218T100000Z").await;
    fleet.decision("route-1", "escalate", "no route").await;
    let sent = fleet.attempts.recv().await.unwrap().title;
    assert_eq!(sent, "demo#12 needs a decision: no route");
    let hub = fleet.notifier();
    let repos = ["demo".to_owned()];
    assert_eq!(gate_speed::round(&hub, &repos).await, Ok(true));
    let state = gate_speed::state(&hub).await.unwrap().unwrap();
    assert!(state.reports.is_empty() && state.through < state.asked);
    let (level, detail) = fleet.check("gate-speed").await;
    assert_eq!(level, Level::Ok);
    assert!(detail.contains("an hour waits"), "{detail}");

    fleet.build("0950", "linux", "fail", "0958", 8).await;
    fleet.after(60);
    let state = fleet.reported("20261218T100000Z").await;
    assert!(
        state.reports[0]
            .body
            .contains("| demo | linux | 1 | 8.00 min |")
    );
    assert_eq!(state.lift, None);
}

/// v2's `settled_orphans_and_expired_active_runs_release_the_hourly_cursor`.
#[tokio::test]
async fn a_gate_that_never_ends_holds_its_hour_for_some_hours_only() {
    let fleet = Fleet::timed(10 * 60 + 1).await;
    let hub = fleet.notifier();
    let repos = ["demo".to_owned()];
    fleet.build("0910", "linux", "running", "", 0).await;
    for platform in ["linux", "macos"] {
        let at = if platform == "linux" { "0920" } else { "0930" };
        fleet.build(at, platform, "fail", "0940", 5).await;
    }
    gate_speed::ask(&hub, "20261218T100000Z").await.unwrap();
    // An earlier tick, given again, asks for nothing.
    gate_speed::ask(&hub, "20261218T090000Z").await.unwrap();
    assert_eq!(gate_speed::round(&hub, &repos).await, Ok(true));
    // Six hours after it was asked, and not after the hour's end.
    fleet.after((5 * 60 + 8) * 60);
    assert_eq!(gate_speed::round(&hub, &repos).await, Ok(true));
    fleet.after(60);
    assert_eq!(gate_speed::round(&hub, &repos).await, Ok(false));
    let state = gate_speed::state(&hub).await.unwrap().unwrap();
    let body = &state.reports[0].body;
    assert!(body.contains("Coverage partial."), "{body}");
    // The hour is fast by what is known, and that is not enough.
    assert_eq!(state.lift, None);
    assert_eq!(state.reports.len(), 1);

    // It holds no later hour: that one is reported at once, whole, and can end the freeze.
    fleet.build("1510", "linux", "fail", "1540", 5).await;
    fleet.build("1520", "macos", "fail", "1540", 5).await;
    fleet.after(51 * 60);
    gate_speed::ask(&hub, "20261218T160000Z").await.unwrap();
    assert_eq!(gate_speed::round(&hub, &repos).await, Ok(false));
    let state = gate_speed::state(&hub).await.unwrap().unwrap();
    let partial = |h: &gate_speed::Hour| h.body.contains("Coverage partial.");
    let partial: Vec<_> = state.reports.iter().map(partial).collect();
    // The hours to 15:00 were in its time, and the one to 16:00 was not.
    assert_eq!(partial, [true, true, true, true, true, true, false]);
    let lift = state.lift.unwrap().end;
    assert_eq!(utc_stamp(lift), "20261218T160000Z");
}

/// The scheduler's clock can be ahead of the notifier's.
#[tokio::test]
async fn an_hour_is_not_reported_before_it_is_over_here() {
    let fleet = Fleet::timed(10 * 60 - 1).await;
    let hub = fleet.notifier();
    let repos = ["demo".to_owned()];
    gate_speed::ask(&hub, "20261218T100000Z").await.unwrap();
    assert_eq!(gate_speed::round(&hub, &repos).await, Ok(true));
    let state = gate_speed::state(&hub).await.unwrap().unwrap();
    assert!(state.reports.is_empty());
    fleet.after(60);
    assert_eq!(gate_speed::round(&hub, &repos).await, Ok(false));
}

#[tokio::test]
async fn a_report_covers_what_happened_since_the_last_one() {
    let fleet = Fleet::new(&[]).await;
    let hub = fleet.notifier();
    assert!(report::post(&hub, "seat-a", "Early.").await.is_err());
    fleet
        .answered("early", "q-00000009", json!({ "choice": "accept" }))
        .await;
    let up = fleet.start().await;
    fleet
        .question("ask-1", "q-00000001", ask("p2", "Pick the base"))
        .await;
    fleet
        .question("ask-2", "q-00000002", ask("p3", "Name it"))
        .await;
    fleet
        .question("ask-3", "q-00000003", ask("p3", "Withdrawn"))
        .await;
    let withdraw = json!({ "type": "withdraw", "reason": "settled" });
    fleet
        .question("end-3", "q-00000003", withdraw.clone())
        .await;
    fleet
        .question_of("seat-b", "end-2", "q-00000002", withdraw)
        .await;
    let choice = json!({ "choice": "option", "option": "a", "text": "The first\ntoken=SECRET" });
    fleet.answered("answer-1", "q-00000001", choice).await;
    fleet.overridden("lander", "o1", "merge", "x", false).await;
    fleet.overridden("lander", "o2", "merge", "x", true).await;
    fleet
        .overridden("watcher", "o3", "skip", "ask-1", false)
        .await;
    fleet
        .overridden("watcher", "o4", "skip", "note-1", false)
        .await;
    fleet
        .overridden("watcher", "o5", "skip", "note-2", false)
        .await;
    fleet
        .overridden("watcher", "o6", "unskip", "note-2", false)
        .await;
    // The report needs no running service.
    up.stop().await;
    fleet.after(3600);
    report::post(&hub, "seat-a", "## Landed\n\nTwo.")
        .await
        .unwrap();
    let doc = hub.doc_get(report::NAME).await.unwrap().unwrap().value;
    assert!(schema::accepts("doc.notifier.report.v1", &doc), "{doc}");
    let since = doc["since"].as_i64().unwrap();
    assert_eq!(doc["through"].as_i64().unwrap() - since, 3600);
    assert_eq!(
        doc["reports"],
        json!([{ "seq": 1, "at": "20261218T010000Z", "body": "## Landed\n\nTwo." }])
    );
    assert_eq!(
        (&doc["sender"], &doc["body"]),
        (&json!("seat-a"), &json!("## Landed\n\nTwo."))
    );
    assert_eq!(
        doc["decisions"],
        json!([{ "thread": "q-00000001", "preview": "option a: The first [redacted]" }])
    );
    // Another seat's withdrawal ends no question.
    let open = doc["questions"].as_array().unwrap();
    assert_eq!((open.len(), &open[0]["title"]), (1, &json!("Name it")));
    assert_eq!(
        doc["overrides"],
        json!([
            { "unit": "lander", "way": "merge", "count": 2, "refused": 1 },
            { "unit": "watcher", "way": "skip", "count": 3 },
            { "unit": "watcher", "way": "unskip", "count": 1 },
        ])
    );
    assert_eq!(
        doc["aside"],
        json!([
            { "unit": "watcher", "id": "ask-1", "kind": "evt.roles.question" },
            { "unit": "watcher", "id": "note-1", "kind": "unknown" },
        ])
    );

    // The next one has nothing of that again but the question that is still open, and the
    // checkpoint of a review report goes on.
    let mut value = doc.clone();
    value["review_checkpoint"] = json!({ "controller": "seat-a", "through": "demo#1@a" });
    fleet.put("notifier", report::NAME, value).await;
    let next = report::post(&hub, "seat-b", "More.").await.unwrap();
    assert!(next.decisions.is_empty() && next.overrides.is_empty() && next.aside.is_empty());
    assert_eq!(next.questions.len(), 1);
    assert_eq!(next.reports.len(), 2);
    assert!(next.review_checkpoint.is_some());
}

#[tokio::test]
async fn the_reports_are_listed_newest_first() {
    let fleet = Fleet::new(&[]).await;
    let hub = fleet.notifier();
    let _up = fleet.start().await;
    for body in [
        "Periodic status for 20261218T000000Z\nOne.",
        "Two.",
        "Three.",
    ] {
        report::post(&hub, "seat-a", body).await.unwrap();
        fleet.after(86_400);
    }
    let list = async |args: &[&str]| {
        let cmd = report::parse(args, None).unwrap();
        report::list(&hub, &cmd).await.unwrap()
    };
    let seqs = |value: &Value| -> Vec<u64> {
        let reports = value["reports"].as_array().unwrap().iter();
        reports.map(|r| r["seq"].as_u64().unwrap()).collect()
    };
    let all = list(&["list"]).await;
    assert_eq!(seqs(&all.value), [3, 2, 1]);
    assert_eq!(all.value.get("read"), None);
    let first = "--- 20261220T000000Z from seat-a (seq 3) ---\nThree.\n";
    assert!(all.text.starts_with(first), "{}", all.text);
    assert_eq!(seqs(&list(&["list", "--days", "2"]).await.value), [3, 2]);
    assert_eq!(seqs(&list(&["list", "--max", "1"]).await.value), [3]);
    let found = list(&["list", "--periodic", "20261218T000000Z"]).await;
    assert_eq!(found.text, "found: seq 1 at 20261218T000000Z\n");
    let absent = list(&["list", "--periodic", "20261219T000000Z"]).await;
    assert_eq!(absent.value["found"], false);
    let none = list(&["list", "--gate-speed"]).await;
    assert_eq!(none.text, "no gate-speed report yet\n");
}

/// Two posts at once: the later takes the revision of the other, and none is lost.
#[tokio::test]
async fn two_reports_at_once_are_both_kept() {
    let fleet = Fleet::new(&[]).await;
    let hub = fleet.notifier();
    let _up = fleet.start().await;
    let (a, b) = tokio::join!(
        report::post(&hub, "seat-a", "A."),
        report::post(&hub, "seat-b", "B.")
    );
    a.unwrap();
    b.unwrap();
    let kept = report::read(&hub).await.unwrap().reports;
    let seqs: Vec<_> = kept.iter().map(|r| r.seq).collect();
    assert_eq!(seqs, [1, 2]);
}
