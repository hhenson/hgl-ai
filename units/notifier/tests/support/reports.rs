//! `doc.notifier.report`, and the gate-speed report with its page, on the played clock.

use super::*;
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_notifier::{gate_speed, report, schema};

const SPEED: &str = "doc.notifier.gate-speed";

#[tokio::test]
async fn report_replay_recognizes_set_aside_reader_stalls() {
    let fleet = Fleet::new(&[]).await;
    fleet.start().await.stop().await;
    for (id, name, version) in [
        ("reader-full", "reader-stopped", 4),
        ("reader-minimal", "reader-stopped-minimal", 4),
        ("reader-wrong-version", "reader-stopped", 2),
    ] {
        let path = format!("watcher/evt.watcher.stall.v4.examples/ok/{name}.json");
        let mut event: Value = serde_json::from_str(&CONTRACTS[&path]).unwrap();
        event["env"]["id"] = json!(id);
        event["env"]["v"] = json!(version);
        fleet
            .bus
            .inject("evt.watcher.stall", serde_json::to_vec(&event).unwrap());
        fleet
            .overridden("watcher", &format!("skip-{id}"), "skip", id, false)
            .await;
    }
    let next = report::post(&fleet.notifier(), "seat-a", "Reader stalls.")
        .await
        .unwrap();
    let aside: Vec<_> = next
        .aside
        .iter()
        .map(|a| (a.id.as_str(), a.kind.as_str()))
        .collect();
    assert_eq!(
        aside,
        [
            ("reader-full", "evt.watcher.stall"),
            ("reader-minimal", "evt.watcher.stall"),
            ("reader-wrong-version", "unknown"),
        ]
    );
}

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

    async fn state(&self, key: &str, value: Value) {
        self.put("state", key, value).await;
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
        json!([{
            "seq": 1,
            "at": "20261218T010000Z",
            "sender": "seat-a",
            "body": "## Landed\n\nTwo.",
        }])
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

#[tokio::test]
async fn a_report_is_found_by_its_sender_and_its_place() {
    let fleet = Fleet::new(&[]).await;
    let hub = fleet.notifier();
    let _up = fleet.start().await;
    let run = async |args: &[&str]| {
        let cmd = report::parse(args, None).unwrap();
        report::list(&hub, &cmd).await
    };
    let none = run(&["show"]).await.unwrap_err();
    assert_eq!(none.to_string(), "no report is held");
    for (seat, body) in [("seat-a", "One."), ("seat-b", "Two."), ("seat-a", "Three.")] {
        report::post(&hub, seat, body).await.unwrap();
        fleet.after(60);
    }
    let of_b = run(&["list", "--from", "seat-b", "--max", "1"]).await;
    let of_b = of_b.unwrap();
    let reports = of_b.value["reports"].as_array().unwrap();
    assert_eq!((reports.len(), &reports[0]["seq"]), (1, &json!(2)));
    assert!(schema::accepts("doc.notifier.report.v1", &of_b.value));
    let of_c = run(&["list", "--from", "seat-c"]).await.unwrap();
    let first = "no report from seat-c in 7 day(s)\n";
    assert!(of_c.text.starts_with(first), "{}", of_c.text);
    let newest = run(&["show"]).await.unwrap();
    let text = "--- 20261218T000200Z from seat-a (seq 3) ---\nThree.\n";
    assert_eq!(newest.text, text);
    let earlier = run(&["show", "2", "--from", "seat-a"]).await.unwrap();
    assert_eq!(earlier.value["body"], "One.");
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

#[tokio::test]
async fn report_list_appends_tasks_paused_hosts_holds_and_yesterdays_landings() {
    let fleet = Fleet::new(&[]).await;
    let hub = fleet.notifier();
    let _up = fleet.start().await;
    report::post(&hub, "seat-a", "Status.").await.unwrap();
    // Advance one day so now is 2026-12-19T00:00:00Z and yesterday is 2026-12-18.
    fleet.after(86_400);

    let long_model = "m".repeat(128);
    let building = json!({
        "repo": "demo",
        "issue": 12,
        "folded": { "place": 100, "id": "evt-1" },
        "state": { "name": "BUILDING", "since": "20261219T000000Z", "place": 100 },
        "pr": { "number": 40, "head": "478ce0807bfbc374b9cf8c0e2bf44376be449701" },
        "workers": [
            {
                "worker": { "kind": "worker", "role": "impl", "repo": "demo", "issue": 12 },
                "number": 1,
                "host": "host-a",
                "account": "claude-a",
                "model": long_model
            },
            {
                "worker": { "kind": "worker", "role": "pin", "repo": "demo", "issue": 12 },
                "number": 1,
                "host": "host-a"
            }
        ],
        "headline": "Build speed improved"
    });
    let waiting = json!({
        "repo": "alpha",
        "issue": 2,
        "folded": { "place": 101, "id": "evt-2" },
        "state": {
            "name": "WAITING",
            "since": "20261218T230000Z",
            "place": 101,
            "for": "turn",
            "detail": "assign"
        },
        "waits": {
            "on": "turn",
            "since": "20261218T230000Z",
            "detail": r#"an "assign" waits behind an unanswered ask"#
        }
    });
    let gone = json!({ "withdrawn": true });
    fleet.state("doc.state.task.demo.12", building).await;
    fleet.state("doc.state.task.alpha.2", waiting).await;
    fleet.state("doc.state.task.demo.99", gone.clone()).await;

    let awake = json!({
        "host": "host-a",
        "power": { "state": "awake" },
        "folded": { "place": 200, "id": "evt-3" }
    });
    let sleeping = json!({
        "host": "host-b",
        "power": { "state": "sleeping", "since": 1000, "grace_until": 2000 },
        "folded": { "place": 201, "id": "evt-4" }
    });
    let draining = json!({
        "host": "build-1",
        "boot": "20261218T040000Z",
        "bridge": {
            "id": "b1",
            "pid": 123,
            "upgrading": false,
            "draining_since": "20261218T150000Z"
        },
        "drain": { "hold": 6, "boot": "20261218T040000Z", "outcome": "stopped" },
        "seats": [
            {
                "seat": "w3",
                "role": "implementor",
                "runtime": "codex",
                "family": "gpt",
                "model": "gpt-6.1-sol",
                "held": { "id": 6, "reason": "kernel update", "queued": 1, "rules": 52 }
            }
        ],
        "folded": { "place": 202, "id": "evt-5" }
    });
    let stale_drain = json!({
        "host": "old-boot",
        "boot": "20261218T080000Z",
        "bridge": {
            "id": "b2",
            "pid": 456,
            "upgrading": false,
            "draining_since": "20261218T050000Z"
        },
        "drain": { "hold": 2, "boot": "20261218T040000Z", "outcome": "stopped" },
        "folded": { "place": 203, "id": "evt-6" }
    });
    let cancelled = json!({
        "host": "resumed",
        "boot": "20261218T040000Z",
        "bridge": {
            "id": "b3",
            "pid": 789,
            "upgrading": false,
            "draining_since": "20261218T140000Z"
        },
        "drain": { "hold": 5, "boot": "20261218T040000Z", "outcome": "not-stopped" },
        "folded": { "place": 204, "id": "evt-6b" }
    });
    let rebooted = json!({
        "host": "rebooted",
        "boot": "20261218T090000Z",
        "power": { "state": "awake" },
        "bridge": {
            "id": "b4",
            "pid": 999,
            "upgrading": false,
            "draining_since": "20261218T050000Z"
        },
        "folded": { "place": 205, "id": "evt-6c" }
    });
    fleet.state("doc.state.host.host-a", awake).await;
    fleet.state("doc.state.host.host-b", sleeping).await;
    fleet.state("doc.state.host.build-1", draining).await;
    fleet.state("doc.state.host.old-boot", stale_drain).await;
    fleet.state("doc.state.host.resumed", cancelled).await;
    fleet.state("doc.state.host.rebooted", rebooted).await;
    fleet.state("doc.state.host.gone", gone).await;

    let long_repo = "r".repeat(100);
    let rules_with_holds = json!({
        "dispatch_hold": {
            "next": 12,
            "holds": [
                {
                    "id": 6,
                    "host": "build-1",
                    "reason": "kernel update",
                    "by": "deploy",
                    "at": "20261218T150000Z",
                    "restart": true
                },
                {
                    "id": 7,
                    "covers": { "kind": "fleet" },
                    "reason": "hub upgrade",
                    "by": "operator",
                    "at": "20261218T160000Z"
                },
                {
                    "id": 8,
                    "covers": { "kind": "account", "account": "claude-b" },
                    "reason": "plan change",
                    "by": "operator",
                    "at": "20261218T170000Z",
                    "until": "20261219T060000Z"
                },
                {
                    "id": 9,
                    "covers": { "kind": "host", "host": "host-a" },
                    "reason": "already ended",
                    "by": "operator",
                    "at": "20261218T120000Z",
                    "until": "20261219T000000Z"
                },
                {
                    "id": 10,
                    "host": "host-b",
                    "reason": "maintenance",
                    "by": "operator",
                    "at": "20261218T180000Z"
                },
                {
                    "id": 11,
                    "covers": {
                        "kind": "seat",
                        "seat": {
                            "kind": "worker",
                            "role": "review-final",
                            "repo": long_repo,
                            "issue": 987
                        }
                    },
                    "reason": "reviewer away",
                    "by": "operator",
                    "at": "20261218T183000Z"
                }
            ]
        }
    });
    fleet.put("rules", RULES, rules_with_holds).await;

    let yesterday = json!({
        "day": "2026-12-18",
        "folded": { "place": 300, "id": "evt-7" },
        "lines": [
            {
                "at": "20261218T090000Z",
                "kind": "release",
                "text": "demo v1.0.0",
                "repo": "demo",
                "version": "v1.0.0"
            },
            {
                "at": "20261218T101500Z",
                "kind": "landing",
                "text": "Fix the queue",
                "repo": "demo",
                "issue": 12,
                "pr": 40
            },
            {
                "at": "20261218T143000Z",
                "kind": "landing",
                "text": "Add report view",
                "repo": "demo",
                "pr": 41
            }
        ],
        "cut": 2
    });
    let today = json!({
        "day": "2026-12-19",
        "folded": { "place": 301, "id": "evt-8" },
        "lines": [
            {
                "at": "20261219T000000Z",
                "kind": "landing",
                "text": "Today landing",
                "repo": "demo",
                "pr": 42
            }
        ]
    });
    fleet.state("doc.state.day.2026-12-18", yesterday).await;
    fleet.state("doc.state.day.2026-12-19", today).await;

    let cmd = report::parse(&["list"], None).unwrap();
    let done = report::list(&hub, &cmd).await.unwrap();
    // Wire shape of doc.notifier.report.v1 stays unchanged.
    let valid = schema::accepts("doc.notifier.report.v1", &done.value);
    assert!(valid, "{}", done.value);

    let text = &done.text;
    let alpha_line = "alpha#2 WAITING 20261218T230000Z turn (assign) (assign waits) - -\n";
    let demo_line = format!(
        "demo#12 BUILDING 20261219T000000Z - #40 impl {long_model}@claude-a (host-a), \
         pin (host-a) — Build speed improved\n"
    );
    let alpha_pos = text.find(alpha_line).expect(text);
    let demo_pos = text.find(&demo_line).expect(text);
    assert!(alpha_pos < demo_pos, "{text}");
    assert!(!text.contains("demo#99"), "{text}");

    let drained = "host build-1: draining since 20261218T150000Z; drained (hold #6); \
                   seat w3 held #6: kernel update\n";
    assert!(text.contains(drained), "{text}");
    assert!(text.contains("host host-b: sleeping\n"), "{text}");
    assert!(!text.contains("host host-a"), "{text}");
    assert!(!text.contains("old-boot"), "{text}");
    assert!(!text.contains("resumed"), "{text}");
    assert!(!text.contains("rebooted"), "{text}");
    assert!(!text.contains("gone"), "{text}");
    let hold6 = "hold #6 (every seat on build-1 (restart, including controller and deputy)): \
                 kernel update (by deploy)\n";
    let hold7 = "hold #7 (fleet): hub upgrade (by operator)\n";
    let hold8 = "hold #8 (account claude-b): plan change (by operator, until 20261219T060000Z)\n";
    let hold10 = "hold #10 (every seat on host-b (except controller and deputy)): \
                  maintenance (by operator)\n";
    let hold11 = format!("hold #11 (seat review-final-{long_repo}#987): reviewer away");
    assert!(text.contains(hold6), "{text}");
    assert!(text.contains(hold7), "{text}");
    assert!(text.contains(hold8), "{text}");
    assert!(text.contains(hold10), "{text}");
    assert!(text.contains(&hold11), "{text}");
    assert!(!text.contains("hold #9"), "{text}");

    let landings = concat!(
        "--- yesterday's landings (2026-12-18) ---\n",
        "landings: 2 (2 day line(s) omitted)\n",
        "  20261218T101500Z demo PR #40 (#12): Fix the queue\n",
        "  20261218T143000Z demo PR #41: Add report view\n",
    );
    assert!(text.contains(landings), "{text}");
    assert!(!text.contains("demo v1.0.0"), "{text}");
    assert!(!text.contains("Today landing"), "{text}");

    // Advance the virtual clock past hold #8's `until` and confirm it drops out.
    fleet.after(6 * 3600);
    let later = report::list(&hub, &cmd).await.unwrap();
    assert!(!later.text.contains("hold #8"), "{}", later.text);
    assert!(later.text.contains("hold #7"), "{}", later.text);
}

/// State writes v1 or v2 under the same key. The trees of each example are refused by the other.
#[tokio::test]
async fn report_list_shows_a_paused_host_the_same_from_v1_and_v2() {
    let fleet = Fleet::new(&[]).await;
    let hub = fleet.notifier();
    let _up = fleet.start().await;
    report::post(&hub, "seat-a", "Status.").await.unwrap();
    let cmd = report::parse(&["list"], None).unwrap();

    let (v1, v2) = ("doc.state.host.v1", "doc.state.host.v2");
    for (id, other) in [(v1, v2), (v2, v1)] {
        let path = format!("state/{id}.examples/ok/from-bridge-host.json");
        let mut host: Value = serde_json::from_str(&CONTRACTS[&path]).unwrap();
        host["host"] = json!("host-a");
        host["boot"] = json!("20261218T040000Z");
        host["power"] = json!({ "state": "sleeping", "since": 1000, "grace_until": 2000 });
        host["bridge"] = json!({
            "id": "b1",
            "pid": 123,
            "upgrading": false,
            "draining_since": "20261218T150000Z"
        });
        host["drain"] = json!({ "hold": 6, "boot": "20261218T040000Z", "outcome": "stopped" });
        host["seats"] = json!([{
            "seat": "w3",
            "role": "implementor",
            "runtime": "codex",
            "family": "gpt",
            "model": "gpt-6.1-sol",
            "held": { "id": 6, "reason": "kernel update", "queued": 1, "rules": 52 }
        }]);
        assert!(schema::accepts(id, &host), "{host}");
        assert!(!schema::accepts(other, &host), "{host}");
        fleet.state("doc.state.host.host-a", host).await;

        let text = report::list(&hub, &cmd).await.unwrap().text;
        let paused = "--- paused hosts and holds ---\n\
                      host host-a: sleeping; draining since 20261218T150000Z; \
                      drained (hold #6); seat w3 held #6: kernel update\n\
                      --- yesterday's landings";
        assert!(text.contains(paused), "{id}: {text}");
    }
}

#[tokio::test]
async fn report_list_handles_empty_and_missing_state_documents() {
    let fleet = Fleet::new(&[]).await;
    let hub = fleet.notifier();
    let _up = fleet.start().await;
    report::post(&hub, "seat-a", "Quiet.").await.unwrap();

    let cmd = report::parse(&["list"], None).unwrap();
    let done = report::list(&hub, &cmd).await.unwrap();
    let expected = "--- tasks ---\n\
                    none\n\
                    --- paused hosts and holds ---\n\
                    none\n\
                    --- yesterday's landings (2026-12-17) ---\n\
                    no day record\n";
    assert!(done.text.contains(expected), "{}", done.text);

    // An existing day record with zero lines renders `landings: 0`.
    let empty_day = json!({
        "day": "2026-12-17",
        "folded": { "place": 1, "id": "evt-0" },
        "lines": []
    });
    fleet.state("doc.state.day.2026-12-17", empty_day).await;
    let done = report::list(&hub, &cmd).await.unwrap();
    let empty_landings = "--- yesterday's landings (2026-12-17) ---\nlandings: 0\n";
    assert!(done.text.contains(empty_landings), "{}", done.text);

    // A missing doc.rules.rules degrades the holds check instead of printing `none`,
    // while retaining any paused host rows.
    let rules_client = fleet.bus.connect("rules");
    let rules_doc = rules_client.doc_get(RULES).await.unwrap().unwrap();
    rules_client
        .doc_delete(RULES, rules_doc.revision)
        .await
        .unwrap();
    let missing_rules = report::list(&hub, &cmd).await.unwrap();
    let expected_missing = "--- paused hosts and holds ---\n\
                            rules holds unavailable: doc.rules.rules is not there\n";
    let t = &missing_rules.text;
    assert!(t.contains(expected_missing), "{t}");
    let sleeping = json!({
        "host": "host-sleep",
        "power": { "state": "sleeping", "since": 100, "grace_until": 200 },
        "folded": { "place": 2, "id": "evt-sleep" }
    });
    fleet.state("doc.state.host.host-sleep", sleeping).await;
    let with_host = report::list(&hub, &cmd).await.unwrap();
    let expected_both = "--- paused hosts and holds ---\n\
                         host host-sleep: sleeping\n\
                         rules holds unavailable: doc.rules.rules is not there\n";
    let t = &with_host.text;
    assert!(t.contains(expected_both), "{t}");
}

#[tokio::test]
async fn report_list_degrades_unreadable_state_docs_and_masks_secrets() {
    let fleet = Fleet::new(&[]).await;
    let hub = fleet.notifier();
    let _up = fleet.start().await;
    report::post(&hub, "seat-a", "Check.").await.unwrap();

    let secret_path = ["/", "home", "/alice/private/key.txt"].concat();
    let detail = format!("token=SECRET_VALUE_1234 at {secret_path}");
    let leaky_task = json!({
        "repo": "demo",
        "issue": 5,
        "folded": { "place": 10, "id": "evt-10" },
        "state": {
            "name": "WAITING",
            "since": "20261218T000000Z",
            "place": 10,
            "for": "owner",
            "detail": detail
        },
        "headline": format!("Path {secret_path} token=OTHER_SECRET_9999")
    });
    let leaky_host = json!({
        "host": "host-z",
        "seats": [
            {
                "seat": "w1",
                "role": "implementor",
                "runtime": "codex",
                "family": "gpt",
                "model": "gpt-6.1-sol",
                "held": {
                    "id": 1,
                    "reason": format!("failed at {secret_path} token=HOST_SECRET_8888"),
                    "queued": 0,
                    "rules": 2
                }
            }
        ],
        "folded": { "place": 11, "id": "evt-11" }
    });
    let broken = json!({ "broken": true });
    let bad_rules = json!({ "dispatch_hold": "not-an-object" });
    fleet.state("doc.state.task.demo.5", leaky_task).await;
    fleet.state("doc.state.task.bad.1", broken.clone()).await;
    fleet.state("doc.state.host.host-z", leaky_host).await;
    fleet.state("doc.state.host.bad", broken.clone()).await;
    fleet.state("doc.state.day.2026-12-17", broken).await;
    fleet.put("rules", RULES, bad_rules).await;

    let cmd = report::parse(&["list"], None).unwrap();
    let done = report::list(&hub, &cmd).await.unwrap();
    let text = &done.text;
    assert!(text.contains("demo#5 WAITING"), "{text}");
    let bad_tasks = "(1 unreadable task document(s) skipped)\n";
    let bad_hosts = "(1 unreadable host document(s) skipped)\n";
    let bad_rules_msg = "rules holds unavailable: doc.rules.rules is not readable\n";
    let held_seat = "host host-z: seat w1 held #1:";
    assert!(text.contains(bad_tasks), "{text}");
    assert!(text.contains(held_seat), "{text}");
    assert!(text.contains(bad_hosts), "{text}");
    assert!(text.contains(bad_rules_msg), "{text}");
    let bad_day = "--- yesterday's landings (2026-12-17) ---\n\
                   unavailable: doc.state.day.2026-12-17 is not readable\n";
    assert!(text.contains(bad_day), "{text}");
    for secret in [
        "SECRET_VALUE_1234",
        "OTHER_SECRET_9999",
        "HOST_SECRET_8888",
        "alice/private",
    ] {
        assert!(!text.contains(secret), "leaked {secret} in {text}");
    }

    // A schema-valid day document whose body date mismatches the requested key degrades.
    let wrong_day = json!({
        "day": "2026-12-18",
        "folded": { "place": 12, "id": "evt-12" },
        "lines": [
            {
                "at": "20261218T010000Z",
                "kind": "landing",
                "text": "Wrong date landing",
                "repo": "demo",
                "pr": 99
            }
        ]
    });
    fleet.state("doc.state.day.2026-12-17", wrong_day).await;
    let mismatched = report::list(&hub, &cmd).await.unwrap();
    let m = &mismatched.text;
    assert!(m.contains(bad_day), "{m}");
    assert!(!m.contains("Wrong date landing"), "{m}");

    // A reader denied access to state and rules still gets the report without failing.
    let allow = ["doc.notifier.report".into()];
    fleet.bus.reads("limited", &allow);
    let limited = fleet.bus.connect("limited");
    let degraded = report::list(&limited, &cmd).await.unwrap();
    let d = &degraded.text;
    let no_day = "--- yesterday's landings (2026-12-17) ---\nunavailable:";
    assert!(d.contains("--- tasks ---\nunavailable:"), "{d}");
    assert!(d.contains("hosts unavailable:"), "{d}");
    assert!(d.contains("rules holds unavailable:"), "{d}");
    assert!(d.contains(no_day), "{d}");
}
