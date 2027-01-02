//! The feed on a hub in memory: what the page is given, and when.
#[path = "support/inputs.rs"]
mod inputs;

use std::{pin::pin, sync::Arc};

use hgl_ai_console::{
    feed::{self, Feed, Turns},
    settings::{Live, Settings},
};
use hgl_ai_kit::{
    Hub,
    hub::{Draft, memory::MemoryHub},
};
use inputs::CONTRACTS;
use serde_json::{Value, json};

const TASK: &str = "doc.state.task.hgl-ai.2448";
const RULES: &str = "doc.rules.rules";

fn example(name: &str) -> Value {
    serde_json::from_str(&CONTRACTS[name]).unwrap()
}

fn building() -> Value {
    example("state/doc.state.task.v1.examples/ok/v3-building.json")
}

struct Page {
    feed: Arc<Feed>,
    hub: MemoryHub,
    from: u64,
}

impl Page {
    fn new() -> Self {
        Self {
            feed: Arc::default(),
            hub: MemoryHub::scripted().0,
            from: 0,
        }
    }

    /// Another page on the same feed.
    fn reader(&self) -> Self {
        Self {
            feed: self.feed.clone(),
            hub: self.hub.clone(),
            from: 0,
        }
    }

    /// Run the feed beside `test`.
    async fn beside(&self, test: impl Future<Output = ()>) {
        let live = Arc::new(Live::fixed(Settings::default()));
        let console = Arc::new(self.hub.connect("console"));
        let follow = pin!(feed::run(self.feed.clone(), console, live));
        tokio::select! {
            () = follow => panic!("the feed ended"),
            () = test => {}
        }
    }

    /// The updates from here on, until one for which `done` holds.
    async fn until(&mut self, done: impl Fn(&Value) -> bool) -> Value {
        let mut changes = self.feed.changes();
        loop {
            changes.borrow_and_update();
            let now = self.hub.connect("console").clock().now();
            let (at, update) = self.feed.since(self.from, now);
            self.from = at;
            if done(&update) {
                return update;
            }
            changes.changed().await.unwrap();
        }
    }
}

fn followed(update: &Value) -> bool {
    let sources = update["status"]["sources"].as_object();
    sources.is_some_and(|s| s.values().all(Value::is_null))
}

#[tokio::test(start_paused = true)]
async fn the_page_has_the_documents_and_each_change_after_them() {
    let page = Page::new();
    let state = page.hub.connect("state");
    let rules = page.hub.connect("rules");
    let first = state.doc_create(TASK, building()).await.unwrap();
    let all = example("rules/doc.rules.v2.examples/ok/fleet.json");
    rules.doc_create(RULES, all.clone()).await.unwrap();
    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        let whole = page.reader().until(|u| u["all"] == true).await;
        // Of the rules the page is given the queue's order, schedules, screen rules,
        // repository/fleet limits, and the ways where there are any.
        let shown = json!({
            "queue_priority": all["queue_priority"],
            "freezes": all["freezes"],
            "schedules": all["schedules"],
            "screen_rules": all["screen_rules"],
            "stall_limits": all["stall_limits"],
            "fleet": {
                "status_post_every": all["fleet"]["status_post_every"],
                "nightly_repos": all["fleet"]["nightly_repos"],
                "open_prs": all["fleet"]["open_prs"],
                "idle_intake_minutes": all["fleet"]["idle_intake_minutes"],
                "priority_idle_minutes": all["fleet"]["priority_idle_minutes"],
            },
        });
        assert_eq!(whole["docs"], json!({ TASK: building(), RULES: shown }));
        assert_eq!(whole["status"]["landed_hours"], 168);
        assert_eq!(whole["status"]["draw_ms"], 1000);
        assert_eq!(whole["status"]["glide_ms"], 300);
        assert_eq!(whole["status"]["weekday_days"], 6);

        let mut changed = building();
        changed["round"] = json!(2);
        let next = state
            .doc_update(TASK, changed.clone(), first)
            .await
            .unwrap();
        let update = reader.until(|u| u.get("docs").is_some()).await;
        assert_eq!(update["docs"], json!({ TASK: changed }));
        assert!(update.get("all").is_none() && update.get("status").is_none());

        state.doc_delete(TASK, next).await.unwrap();
        let update = reader.until(|u| u.get("docs").is_some()).await;
        assert_eq!(update["docs"], json!({ TASK: null }));
        // A page that is opened now does not hear of it.
        reader.from = 0;
        let whole = reader.until(|_| true).await;
        assert!(whole["docs"].get(TASK).is_none());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_page_has_the_ways_of_working() {
    let page = Page::new();
    let rules = page.hub.connect("rules");
    let all = example("rules/doc.rules.v2.examples/ok/ways.json");
    rules.doc_create(RULES, all.clone()).await.unwrap();
    let mut reader = page.reader();
    page.beside(async {
        let update = reader.until(|u| u["docs"].get(RULES).is_some()).await;
        assert_eq!(update["docs"][RULES], json!({ "ways": all["ways"] }));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_page_has_schedules_screen_rules_and_limits_masked() {
    let page = Page::new();
    let rules = page.hub.connect("rules");
    let fleet = example("rules/doc.rules.v2.examples/ok/fleet.json");
    let mut screen = example("rules/doc.rules.v2.examples/ok/screen-rule-in-act.json");
    let path = ["/", "ho", "me", "/alice/key.pem"].concat();
    let ghp_val = ["gh", "p_", "abcdefghijklmnop"].concat();
    let sched_secret = ["token", "=", "hunter22"].concat();
    let sched_secret_2 = ["token", "=", "s3cr3t99"].concat();
    let rule_secret = ["gh", "p_", "0123456789ab"].concat();
    let repo_secret = ["sk-", "ant-", "0123456789ab"].concat();
    let does = format!("Uses {ghp_val} and {path} now");
    screen["screen_rules"]["r1"]["does"] = json!(does);
    let mut secret_rule = screen["screen_rules"]["r1"].clone();
    secret_rule["id"] = json!(rule_secret);
    secret_rule["does"] = json!("routes review");
    screen["screen_rules"][&rule_secret] = secret_rule;
    let mut schedules = fleet["schedules"].clone();
    for secret in [&sched_secret, &sched_secret_2] {
        let mut entry = fleet["schedules"]["watch"].clone();
        entry["name"] = json!(secret);
        schedules[secret] = entry;
    }
    let mut start_labels = serde_json::Map::new();
    start_labels.insert("demo".into(), json!(["unit:console"]));
    start_labels.insert(repo_secret.clone(), json!(["unit:rules"]));
    let mut freezes = serde_json::Map::new();
    freezes.insert(
        "demo".into(),
        json!({
            "reason": format!("check {sched_secret} in {path}"),
            "by": "owner",
            "at": "20261218T090000Z",
        }),
    );
    freezes.insert(
        repo_secret.clone(),
        json!({
            "reason": "hold",
            "by": "owner",
            "at": "20261218T090000Z",
        }),
    );
    let mut open_prs = serde_json::Map::new();
    open_prs.insert("demo".into(), json!(4));
    open_prs.insert(repo_secret.clone(), json!(2));
    let doc = json!({
        "repos": ["demo", &repo_secret],
        "queue_priority": [&repo_secret, "demo"],
        "start_labels": start_labels,
        "freezes": freezes,
        "tasks_in_hand": 6,
        "schedules": schedules,
        "screen_rules": screen["screen_rules"],
        "stall_limits": { "turn_timeout": "2h", "min_free_gb": 200 },
        "triage": { "repos": ["demo", &repo_secret], "new_issues": 5, "schedule": "watch" },
        "fleet": {
            "open_prs": open_prs,
            "nightly_repos": ["demo", &repo_secret],
            "feature_intake": true,
            "idle_intake_minutes": 30,
            "priority_idle_minutes": 15,
            "status_post_every": "3h",
            "builder_drains": { "build-1": "maintenance" },
            "owner_only": ["not sent to the page"],
        },
    });
    let state = page.hub.connect("state");
    let mut task = building();
    task["repo"] = json!(&repo_secret);
    let task_doc = "doc.state.task.masked.2448";
    state.doc_create(task_doc, task).await.unwrap();
    rules.doc_create(RULES, doc).await.unwrap();
    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        let whole = page.reader().until(|u| u["all"] == true).await;
        let wire = whole.to_string();
        for secret in [
            sched_secret.as_str(),
            sched_secret_2.as_str(),
            rule_secret.as_str(),
            repo_secret.as_str(),
            ghp_val.as_str(),
            path.as_str(),
            "hunter22",
            "s3cr3t99",
            "0123456789ab",
            "abcdefghijklmnop",
        ] {
            assert!(!wire.contains(secret), "feed leaked {secret}: {wire}");
        }
        let shown = &whole["docs"][RULES];
        let shown_task = &whole["docs"][task_doc];
        let sched_a = feed::mask_key(&sched_secret);
        let sched_b = feed::mask_key(&sched_secret_2);
        let rule_key = feed::mask_key(&rule_secret);
        let repo_key = feed::mask_key(&repo_secret);
        assert_ne!(sched_a, sched_b);
        for key in [&sched_a, &sched_b, &rule_key, &repo_key] {
            assert!(key.starts_with("[redacted]#"), "{key}");
        }
        let expected_repos = json!(["demo", &repo_key]);
        assert_eq!(shown["repos"], expected_repos);
        assert_eq!(shown["queue_priority"], json!([&repo_key, "demo"]));
        assert_eq!(shown_task["repo"], json!(&repo_key));
        assert_eq!(shown["fleet"]["nightly_repos"], expected_repos);
        assert_eq!(shown["triage"]["repos"], expected_repos);
        assert_eq!(shown["tasks_in_hand"], json!(6));
        assert_eq!(shown["start_labels"]["demo"], json!(["unit:console"]));
        assert_eq!(shown["start_labels"][&repo_key], json!(["unit:rules"]));
        assert_eq!(shown["triage"]["new_issues"], json!(5));
        assert_eq!(shown["stall_limits"]["min_free_gb"], json!(200));
        let scheds = &shown["schedules"];
        assert_eq!(scheds["watch"], fleet["schedules"]["watch"]);
        assert_eq!(scheds["nightly"], fleet["schedules"]["nightly"]);
        assert_eq!(scheds[&sched_a]["name"], json!("[redacted]"));
        assert_eq!(scheds[&sched_b]["name"], json!("[redacted]"));
        assert_eq!(scheds.as_object().unwrap().len(), 4);
        let rules_map = &shown["screen_rules"];
        assert_eq!(
            rules_map["r1"]["does"],
            json!("Uses [redacted] and [redacted] now")
        );
        assert_eq!(rules_map[&rule_key]["id"], json!("[redacted]"));
        assert_eq!(rules_map.as_object().unwrap().len(), 2);
        assert_eq!(
            shown["freezes"]["demo"]["reason"],
            json!("check [redacted] in [redacted]")
        );
        assert_eq!(shown["freezes"][&repo_key]["reason"], json!("hold"));
        let prs = &shown["fleet"]["open_prs"];
        assert_eq!(prs["demo"], json!(4));
        assert_eq!(prs[&repo_key], json!(2));
        assert_eq!(prs.as_object().unwrap().len(), 2);
        assert!(shown["fleet"].get("owner_only").is_none());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_page_has_what_the_deputy_may_do_and_its_turns() {
    let page = Page::new();
    let ok = "rules/doc.rules.v2.examples/ok";
    let mut all = example(&format!("{ok}/deputy.json"));
    for part in ["powers", "wakes"] {
        all[part] = example(&format!("{ok}/{part}.json"))[part].take();
    }
    all["deputy"]["name"] = json!("aide_1");
    let acts = example("owner/doc.owner.acts.v1.examples/ok/two-acts.json");
    let seat = example("usage/doc.usage.seat.v1.examples/ok/deputy-days.json");
    let mut counted =
        example("notifier/doc.notifier.wakes.v1.examples/ok/with-the-notifiers-own-parts.json");
    counted["most_minutes"] = json!(2880);
    let (cards, turns) = ("doc.owner.acts", "doc.usage.seat.control.aide_5f1");
    let counts = "doc.notifier.wakes";
    for (unit, name, doc) in [
        ("rules", RULES, &all),
        ("owner", cards, &acts),
        ("usage", turns, &seat),
        ("notifier", counts, &counted),
    ] {
        let hub = page.hub.connect(unit);
        hub.doc_create(name, doc.clone()).await.unwrap();
    }
    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        let whole = page.reader().until(|u| u["all"] == true).await;
        // Not its issue for decisions, nor its last turn.
        let mut deputy = all["deputy"].clone();
        deputy.as_object_mut().unwrap().remove("decisions_issue");
        let rules = json!({ "powers": all["powers"], "wakes": all["wakes"], "deputy": deputy });
        let turned = json!({ "days": seat["days"] });
        // Not what still gathers.
        let by_day = json!({ "days": counted["days"], "most_minutes": 2880 });
        assert_eq!(
            whole["docs"],
            json!({ RULES: rules, cards: acts, turns: turned, counts: by_day })
        );
    })
    .await;
}

/// Of the seats the page follows those that answer in a thread, and not the workers.
#[tokio::test(start_paused = true)]
async fn the_page_has_what_a_control_seat_does_now() {
    let page = Page::new();
    let state = page.hub.connect("state");
    let ok = "state/doc.state.seat.v2.examples/ok";
    let mut seat = example(&format!("{ok}/v3-deputy.json"));
    seat["state"] = json!("busy");
    seat["turn"] = json!({ "started_at": "20261223T160000Z" });
    let worker = example(&format!("{ok}/v3-worker-bound.json"));
    let name = "doc.state.seat.control.deputy";
    state.doc_create(name, seat.clone()).await.unwrap();
    let other = "doc.state.seat.worker.impl.demo.12";
    state.doc_create(other, worker).await.unwrap();
    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        let whole = page.reader().until(|u| u["all"] == true).await;
        let shown = json!({ "role": "deputy", "state": "busy", "turn": seat["turn"] });
        assert_eq!(whole["docs"], json!({ name: shown }));
        assert_eq!(whole["status"]["quiet_hours"], 4);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_page_has_triage_seat_state_and_turns() {
    let page = Page::new();
    let state = page.hub.connect("state");
    let usage = page.hub.connect("usage");
    let mut seat = example("state/doc.state.seat.v2.examples/ok/v3-deputy.json");
    seat["role"] = json!("triage");
    seat["state"] = json!("idle");
    seat["activity"] = json!({
        "observed_since": "20261223T100000Z",
        "last_turn_ended_at": "20261223T150000Z",
    });
    let mut turns = example("usage/doc.usage.seat.v1.examples/ok/deputy-days.json");
    turns["seat"] = json!("triage");
    turns["last"]["seat"] = json!("triage");
    turns["last"]["role"] = json!("triage");
    turns["days"] = json!([{
        "day": "2026-12-24",
        "for": "triage",
        "model": "claude-opus-5-5",
        "turns": 4,
        "cost": {
            "input_tokens": 200_000,
            "output_tokens": 4_000,
            "cost": 1.2,
            "currency": "USD",
        },
    }]);
    let state_key = "doc.state.seat.control.triage";
    let usage_key = "doc.usage.seat.control.triage";
    state.doc_create(state_key, seat.clone()).await.unwrap();
    usage.doc_create(usage_key, turns.clone()).await.unwrap();
    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        let whole = page.reader().until(|u| u["all"] == true).await;
        assert_eq!(
            whole["docs"],
            json!({
                state_key: {
                    "role": "triage",
                    "state": "idle",
                    "activity": seat["activity"],
                },
                usage_key: {
                    "days": turns["days"],
                },
            })
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_withdrawn_task_goes_and_a_bad_one_is_named() {
    let page = Page::new();
    let state = page.hub.connect("state");
    let mut reader = page.reader();
    let at = state.doc_create(TASK, building()).await.unwrap();
    page.beside(async {
        reader.until(followed).await;
        let gone = json!({ "repo": "hgl-ai", "issue": 2448, "withdrawn": true });
        let at = state.doc_update(TASK, gone, at).await.unwrap();
        let update = reader.until(|u| u["docs"].get(TASK).is_some()).await;
        assert_eq!(update["docs"][TASK], Value::Null);

        let bad = json!({ "repo": "hgl-ai" });
        let at = state.doc_update(TASK, bad, at).await.unwrap();
        let update = reader.until(|u| u["status"].is_object()).await;
        assert_eq!(update["status"]["refused"], json!([TASK]));
        // The page knows already that it is gone.
        assert!(update["docs"].is_null());
        assert!(page.feed.check().detail.contains(TASK));

        state.doc_update(TASK, building(), at).await.unwrap();
        let update = reader.until(|u| u["docs"].get(TASK).is_some()).await;
        assert_eq!(update["docs"][TASK], building());
        assert_eq!(update["status"]["refused"], json!([]));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_secret_in_a_document_is_masked() {
    let page = Page::new();
    let state = page.hub.connect("state");
    let mut task = building();
    task["state"]["detail"] = json!("password=hunter22 was refused");
    task["state"]["name"] = json!("WAITING");
    task["state"]["for"] = json!("owner");
    state.doc_create(TASK, task).await.unwrap();
    let mut reader = page.reader();
    page.beside(async {
        let update = reader.until(|u| u["docs"].get(TASK).is_some()).await;
        let detail = &update["docs"][TASK]["state"]["detail"];
        assert_eq!(detail, "[redacted] was refused");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_page_is_told_when_the_hub_is_lost_and_when_it_is_back() {
    let page = Page::new();
    let state = page.hub.connect("state");
    state.doc_create(TASK, building()).await.unwrap();
    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        page.hub.cut("stream:KV_doc_state", 0);
        let update = reader.until(|u| u["status"]["lost"].is_string()).await;
        // What was read is kept.
        assert!(update.get("docs").is_none());
        assert!(page.feed.check().detail.contains("no answer from the hub"));
        reader
            .until(|u| u["status"].get("lost") == Some(&Value::Null))
            .await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_bucket_made_again_leaves_nothing_of_the_old() {
    let page = Page::new();
    let state = page.hub.connect("state");
    state.doc_create(TASK, building()).await.unwrap();
    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        page.hub.remake_stream("KV_doc_state");
        let update = reader.until(|u| u["docs"].get(TASK).is_some()).await;
        assert_eq!(update["docs"][TASK], Value::Null);
        // The new bucket is followed, which the same update can say.
        if !followed(&update) {
            reader.until(followed).await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_task_that_ended_long_ago_is_not_given_to_a_new_page() {
    let page = Page::new();
    let state = page.hub.connect("state");
    let now = page.hub.connect("console").clock().now();
    let kept = i64::from(hgl_ai_console::settings::Tuning::default().landed_hours);
    for (n, hours) in [(1, kept - 1), (2, kept + 1)] {
        let since = hgl_ai_kit::clock::utc_stamp(now - chrono::Duration::hours(hours));
        let done = json!({ "repo": "hgl-ai", "issue": n, "landed": { "place": 9 },
            "folded": { "place": 9, "id": "evt-9" },
            "state": { "name": "DONE", "since": since, "place": 9 } });
        let name = format!("doc.state.task.hgl-ai.{n}");
        state.doc_create(&name, done).await.unwrap();
    }
    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        reader.from = 0;
        let whole = reader.until(|u| u["all"] == true).await;
        let names: Vec<_> = whole["docs"].as_object().unwrap().keys().collect();
        assert_eq!(names, ["doc.state.task.hgl-ai.1"]);
    })
    .await;
}

#[tokio::test]
async fn a_timeline_is_read_with_all_its_parts() {
    let hub = MemoryHub::scripted().0;
    let state = hub.connect("state");
    let console = hub.connect("console");
    let key = "hgl-ai.2448";
    assert_eq!(feed::timeline(&console, key).await.unwrap(), None);

    let whole = example("state/doc.state.timeline.v1.examples/ok/assigned-and-coding.json");
    let rows = whole["rows"].as_array().unwrap();
    let (mut first, mut second) = (whole.clone(), whole.clone());
    first["rows"] = json!(rows[..2]);
    first["parts"] = json!(2);
    second["rows"] = json!(rows[2..]);
    second["part"] = json!(2);
    second.as_object_mut().unwrap().remove("parts");
    let name = format!("doc.state.timeline.{key}");
    state.doc_create(&name, first).await.unwrap();
    assert!(feed::timeline(&console, key).await.is_err());
    state
        .doc_create(&format!("{name}.2"), second)
        .await
        .unwrap();
    let read = feed::timeline(&console, key).await.unwrap().unwrap();
    assert_eq!(&read, rows);
}

/// The timeline's row of an event, which `bridge` publishes under `id`.
async fn turn(bridge: &dyn Hub, id: &str, body: Value) -> Value {
    let event = Draft::new("evt.bridge.turn", body).v(3).id(id.to_owned());
    let place = bridge.publish(event).await.unwrap().place;
    json!({ "kind": "evt.bridge.turn", "id": id, "place": place.seq })
}

#[tokio::test]
async fn the_turns_that_ended_at_the_time_limit_are_counted_once_each() {
    let hub = MemoryHub::scripted().0;
    let bridge = hub.connect("bridge");
    let console = hub.connect("console");
    let of = |name: &str| {
        let file = format!("bridge/evt.bridge.turn.v3.examples/ok/{name}.json");
        example(&file)["body"].take()
    };
    let ended = |n: u32, ending: Value| {
        let mut body = of("failed");
        body["id"] = json!(format!("20261219T12000{n}Z-host-a-impl-demo-16-1-{n}"));
        body["ending"] = ending;
        body
    };
    let time = json!({ "kind": "limit", "limit": "time" });
    let mut no_model = ended(5, time.clone());
    no_model["family"] = Value::Null;
    let mut rows = vec![
        turn(&bridge, "e-0", of("started")).await,
        turn(&bridge, "e-1", ended(1, time.clone())).await,
        // The same turn again, as after a replay.
        turn(&bridge, "e-2", ended(1, time.clone())).await,
        turn(&bridge, "e-3", ended(2, time)).await,
        turn(
            &bridge,
            "e-4",
            ended(3, json!({ "kind": "limit", "limit": "memory" })),
        )
        .await,
        turn(
            &bridge,
            "e-5",
            ended(4, json!({ "kind": "crashed", "exit": 1 })),
        )
        .await,
        // These ran no model.
        turn(&bridge, "e-6", of("no-model-round-end-alone")).await,
        turn(&bridge, "e-10", no_model).await,
        json!({ "kind": "evt.forge.issue", "id": "e-7", "place": 1 }),
    ];
    let turns = Turns::default();
    let live = Live::default();
    let read = turns.count(&console, &rows, &live).await.unwrap();
    assert_eq!(read, json!({ "ended": 4, "limited": 2, "unread": 0 }));

    // An event that was read is not asked for again: this hub has none of them.
    let empty = MemoryHub::scripted().0.connect("console");
    assert_eq!(turns.count(&empty, &rows, &live).await.unwrap(), read);
    let anew = Turns::default().count(&empty, &rows, &live).await.unwrap();
    assert_eq!(anew, json!({ "ended": 0, "limited": 0, "unread": 8 }));

    // One that the hub no longer has, and one whose place has another event now.
    rows.push(json!({ "kind": "evt.bridge.turn", "id": "e-8", "place": 900 }));
    rows[1]["id"] = json!("e-9");
    rows[2]["id"] = json!("e-9");
    let read = turns.count(&console, &rows, &live).await.unwrap();
    assert_eq!(read, json!({ "ended": 3, "limited": 1, "unread": 3 }));
    let none = turns.count(&console, &[], &live).await.unwrap();
    assert_eq!(none, json!({ "ended": 0, "limited": 0, "unread": 0 }));
}

#[tokio::test(start_paused = true)]
async fn of_a_worker_the_page_is_given_the_present_turn_alone() {
    let page = Page::new();
    let state = page.hub.connect("state");
    let mut worker = example("state/doc.state.seat.v2.examples/ok/v3-worker-bound.json");
    let turn = json!({ "started_at": "20261223T160000Z" });
    worker["turn"] = turn.clone();
    let name = "doc.state.seat.worker.impl.demo.12";
    let at = state.doc_create(name, worker.clone()).await.unwrap();
    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        let whole = page.reader().until(|u| u["all"] == true).await;
        assert_eq!(whole["docs"], json!({ name: { "turn": turn } }));
        assert_eq!(whole["status"]["turn_minutes"], 120);

        worker.as_object_mut().unwrap().remove("turn");
        state.doc_update(name, worker, at).await.unwrap();
        let update = reader
            .until(|u| u["docs"][name] == Value::Null && !u["docs"].is_null())
            .await;
        assert_eq!(update["docs"], json!({ name: null }));
    })
    .await;
}

#[tokio::test]
async fn a_task_has_its_reviews_and_no_comment() {
    let hub = MemoryHub::scripted().0;
    let state = hub.connect("state");
    let console = hub.connect("console");
    let key = "demo.17";
    assert!(feed::reviews(&console, key).await.unwrap().is_empty());

    let thread = example("state/doc.state.thread.v2.examples/ok/edited-issue-and-reply.json");
    let name = format!("doc.state.thread.{key}");
    let at = state.doc_create(&name, thread.clone()).await.unwrap();
    let read = feed::reviews(&console, key).await.unwrap();
    let review = &thread["reviews"][0];
    assert_eq!(read.len(), 1);
    assert_eq!(read[0]["findings"], review["findings"]);
    assert_eq!(read[0]["at"], review["at"]);
    assert!(read[0].get("author").is_none(), "{read:?}");

    let bad = json!({ "repo": "demo", "reviews": 7 });
    state.doc_update(&name, bad, at).await.unwrap();
    assert!(feed::reviews(&console, key).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_build_stays_for_machine_activity_after_it_has_ended() {
    let page = Page::new();
    let builder = page.hub.connect("builder");
    let running = example("builder/doc.builder.build.v2.examples/ok/running-handed-off.json");
    let ended = example("builder/doc.builder.build.v2.examples/ok/ready-test-plan.json");
    let live = "doc.builder.build.live";
    let at = builder.doc_create(live, running.clone()).await.unwrap();
    for n in 0..3 {
        let name = format!("doc.builder.build.old-{n}");
        builder.doc_create(&name, ended.clone()).await.unwrap();
    }
    let bad = json!({ "status": "pass" });
    let old = "doc.builder.build.old-bad";
    builder.doc_create(old, bad).await.unwrap();
    let bad = json!({ "status": "running" });
    let odd = "doc.builder.build.odd";
    builder.doc_create(odd, bad).await.unwrap();

    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        let mut new = reader.reader();
        let all = new.until(followed).await;
        assert_eq!(all["status"]["refused"], json!([odd, old]));
        let docs = all["docs"].as_object().unwrap();
        assert_eq!(
            docs.keys().collect::<Vec<_>>(),
            [
                live,
                "doc.builder.build.old-0",
                "doc.builder.build.old-1",
                "doc.builder.build.old-2"
            ]
        );
        assert_eq!(docs[live]["steps"], running["steps"]);
        assert!(docs[live].get("handoff").is_none());
        assert_eq!(
            docs["doc.builder.build.old-0"]["ended_at"],
            ended["ended_at"]
        );

        builder.doc_update(live, ended.clone(), at).await.unwrap();
        let update = new.until(|u| u["docs"][live]["status"] == "pass").await;
        assert_eq!(update["docs"][live]["ended_at"], ended["ended_at"]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_page_is_told_which_first_tests_failed() {
    let page = Page::new();
    let (builder, tester) = (page.hub.connect("builder"), page.hub.connect("tester"));
    for issue in 8..=10 {
        let mut build = example("builder/doc.builder.build.v2.examples/ok/ready-worker.json");
        let id = format!("20261220-020100-ab00{issue:02}");
        let name = format!("doc.builder.build.{id}");
        build["id"] = json!(id);
        build["asked"]["request"]["body"]["issue"] = json!(issue);
        builder.doc_create(&name, build).await.unwrap();
    }
    let now = page.hub.connect("console").clock().now();
    let ended = |hours: i64| hgl_ai_kit::clock::utc_stamp(now - chrono::Duration::hours(hours));
    let run = |issue: u64, status: &str, hours: i64| {
        let mut run = example("tester/doc.tester.run.v2.examples/ok/ready-worker.json");
        run["id"] = json!(format!("20261220-0202{issue:02}-cd0000"));
        run["build"] = json!(format!("20261220-020100-ab00{issue:02}"));
        run["status"] = json!(status);
        run["ended_at"] = json!(ended(hours));
        run
    };
    // Older than the good one of its task, and not as its contract has it.
    let mut bad = run(8, "fail", 31);
    bad["id"] = json!("20261220-020101-cd0000");
    bad["platform"] = json!("no-platform");
    let runs = [
        run(8, "pass", 30),
        run(9, "running", 0),
        // It ended before the eight days that the page counts.
        run(10, "fail", 193),
        bad,
    ];
    let mut at = Vec::new();
    for (n, run) in runs.into_iter().enumerate() {
        let name = format!("doc.tester.run.{n}");
        at.push(tester.doc_create(&name, run).await.unwrap());
    }

    let first = |hours: i64, failed: bool| json!({ "repo": "demo", "platform": "linux-x86_64", "at": ended(hours), "failed": failed });
    let mut reader = page.reader();
    page.beside(async {
        // Not before all is read.
        let read = reader.until(|u| u.get("first_tests").is_some()).await;
        assert_eq!(read["first_tests"], json!([first(30, false)]));
        page.reader().until(followed).await;

        let failed = run(9, "fail", 1);
        tester
            .doc_update("doc.tester.run.1", failed, at[1])
            .await
            .unwrap();
        let update = reader.until(|u| u.get("first_tests").is_some()).await;
        let both = json!([first(30, false), first(1, true)]);
        assert_eq!(update["first_tests"], both);
        // The run itself stays for its machine's activity, and a new page has the first tests too.
        assert_eq!(update["docs"]["doc.tester.run.1"]["status"], "fail");
        assert_eq!(update["docs"]["doc.tester.run.1"]["ended_at"], ended(1));
        reader.from = 0;
        assert_eq!(reader.until(|_| true).await["first_tests"], both);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_page_is_told_up_to_which_commit_main_is_tested() {
    let page = Page::new();
    let (builder, tester) = (page.hub.connect("builder"), page.hub.connect("tester"));
    let lander = page.hub.connect("lander");
    let mut build = example("builder/doc.builder.build.v5.examples/ok/passed.json");
    build["asked"]["request"]["body"]["matrix"] =
        json!([{ "unit": "cli", "platform": "linux", "arch": "x86_64", "id": build["id"] }]);
    let run = example("tester/doc.tester.run.v3.examples/ok/passed.json");
    let waiting = example("tester/doc.tester.run.v3.examples/ok/main.json");
    let id = |doc: &Value| doc["id"].as_str().unwrap().to_owned();
    let name = format!("doc.builder.build.{}", id(&build));
    builder.doc_create(&name, build.clone()).await.unwrap();
    let tests = format!("doc.tester.run.{}", id(&run));
    let at = tester.doc_create(&tests, waiting).await.unwrap();
    let land = async |from: char, to: char| {
        let sha = |c: char| c.to_string().repeat(40);
        let example = example("lander/evt.lander.landed.v1.examples/ok/by-rules.json");
        let mut body = example["body"].clone();
        body["merge"] = json!({
            "merge_commit": sha(to), "resulting_main": sha(to), "previous_main": sha(from),
        });
        let about = json!({ "repo": "demo", "issue": 7, "pr": 8, "head": sha('9') });
        let event =
            Draft::new("evt.lander.landed", body).about(serde_json::from_value(about).unwrap());
        lander.publish(event).await.unwrap();
    };
    land('a', '1').await;
    land('1', '2').await;

    let head = &build["head"];
    let tested = |later: u64| {
        json!([{ "repo": "demo", "tested": [{
            "head": head, "later": later, "more": false, "unordered": false,
            "ran": [{ "unit": "cli", "platform": "linux-x86_64" }],
        }], "others": [] }])
    };
    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        let all = reader.reader().until(followed).await;
        // A test run of main that waits is shown as any other, and none is refused.
        assert_eq!(all["status"]["refused"], json!([]));
        assert_eq!(all["docs"][&tests]["purpose"], "main");
        let running = json!([{ "head": head, "state": "running", "of": [], "missing": [] }]);
        let going = json!([{ "repo": "demo", "tested": [], "others": [], "newest": running }]);
        assert_eq!(all["main_tests"], going);

        tester.doc_update(&tests, run, at).await.unwrap();
        let told = |u: &Value| u.get("main_tests").is_some();
        assert_eq!(reader.until(told).await["main_tests"], tested(1));
        // The next landing is counted without a change of a document.
        land('2', '3').await;
        assert_eq!(reader.until(told).await["main_tests"], tested(2));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_page_has_a_title_and_no_more_of_the_text() {
    let page = Page::new();
    let state = page.hub.connect("state");
    let name = "doc.state.thread.demo.7";
    let mut thread = example("state/doc.state.thread.v2.examples/ok/edited-issue-and-reply.json");
    let title = thread["issue_text"]["title"].clone();
    assert!(title.is_string());
    let at = state.doc_create(name, thread.clone()).await.unwrap();
    // A later part has no title.
    let part = example("state/doc.state.thread.v2.examples/ok/second-part.json");
    let second = "doc.state.thread.demo.7.2";
    state.doc_create(second, part).await.unwrap();

    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        let all = reader.reader().until(followed).await;
        let shown = json!({ "issue_text": { "title": title } });
        assert_eq!(all["docs"], json!({ name: shown }));

        // A comment changes nothing that the page has. A new title does.
        thread["comments"] = json!([]);
        let at = state.doc_update(name, thread.clone(), at).await.unwrap();
        thread["issue_text"]["title"] = json!("another title");
        state.doc_update(name, thread, at).await.unwrap();
        let update = reader.until(|u| u["docs"].is_object()).await;
        let shown = json!({ "issue_text": { "title": "another title" } });
        assert_eq!(update["docs"], json!({ name: shown }));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_page_is_not_given_who_answered() {
    let page = Page::new();
    let owner = page.hub.connect("owner");
    let name = "doc.owner.thread.q-0123abcd";
    let mut thread = example("owner/doc.owner.thread.v1.examples/ok/question-answer-dropped.json");
    owner.doc_create(name, thread.clone()).await.unwrap();
    let mut reader = page.reader();
    page.beside(async {
        let all = reader.until(|u| u["docs"].get(name).is_some()).await;
        // Keep the answer and message metadata. Load the words on demand.
        let mut named = 0;
        let messages = thread["messages"].as_array_mut().unwrap();
        for said in messages.iter_mut() {
            let said = said.as_object_mut().unwrap();
            named += usize::from(said.remove("user").is_some());
            said.remove("body");
            said.remove("handle");
        }
        let answer = thread["answer"].as_object_mut().unwrap();
        assert!(named > 0 && answer.remove("user").is_some() && answer.remove("handle").is_some());
        assert_eq!(all["docs"][name], thread);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_page_has_usual_step_durations() {
    let page = Page::new();
    let state = page.hub.connect("state");
    let name = "doc.state.usual.demo";
    let mut usual = example("state/doc.state.usual.v1.examples/ok/steps.json");
    let at = state.doc_create(name, usual.clone()).await.unwrap();
    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        let whole = page.reader().until(|u| u["all"] == true).await;
        assert_eq!(whole["docs"], json!({ name: { "rows": usual["rows"] } }));

        // Only `folded` changed: nothing that the page has changed.
        usual["folded"]["place"] = json!(130413);
        let at = state.doc_update(name, usual.clone(), at).await.unwrap();
        // A change to `rows` reaches the page.
        usual["rows"][0]["usual_s"] = json!(3000);
        let at = state.doc_update(name, usual.clone(), at).await.unwrap();
        let update = reader.until(|u| u["docs"].is_object()).await;
        assert_eq!(update["docs"], json!({ name: { "rows": usual["rows"] } }));

        // A document that breaks its contract is refused and removed from the page.
        let bad = example("state/doc.state.usual.v1.examples/bad/no-folded.json");
        let at = state.doc_update(name, bad, at).await.unwrap();
        let update = reader
            .until(|u| u["status"]["refused"] == json!([name]))
            .await;
        assert_eq!(update["docs"], json!({ name: null }));

        state.doc_update(name, usual, at).await.unwrap();
        let update = reader.until(|u| u["docs"].get(name).is_some()).await;
        assert!(update["docs"][name]["rows"].is_array());
        assert_eq!(update["status"]["refused"], json!([]));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_host_of_either_version_gives_the_page_the_same() {
    let page = Page::new();
    let state = page.hub.connect("state");
    let shown = json!({
        "host": "host-a",
        "units": [{ "unit": "bridge", "version": "3.0.1" }],
    });
    // Each is good as its own version alone.
    for version in ["v1", "v2"] {
        let mut host = example(&format!(
            "state/doc.state.host.{version}.examples/ok/from-bridge-host.json"
        ));
        for field in ["host", "units"] {
            host[field] = shown[field].clone();
        }
        let name = format!("doc.state.host.{version}");
        state.doc_create(&name, host).await.unwrap();
    }
    let bad = example("state/doc.state.host.v2.examples/bad/tree-without-size.json");
    state.doc_create("doc.state.host.bad", bad).await.unwrap();
    page.beside(async {
        let update = page.reader().until(followed).await;
        assert_eq!(
            update["docs"],
            json!({ "doc.state.host.v1": shown, "doc.state.host.v2": shown })
        );
        assert_eq!(update["status"]["refused"], json!(["doc.state.host.bad"]));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn usual_step_durations_enforce_reader_checks() {
    let page = Page::new();
    let state = page.hub.connect("state");
    let name = "doc.state.usual.demo";
    let valid = example("state/doc.state.usual.v1.examples/ok/steps.json");
    let at = state.doc_create(name, valid.clone()).await.unwrap();
    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;

        // Duplicate (state, for, unit) keys are refused.
        let mut dup = valid.clone();
        let extra = json!({
            "state": "CODING",
            "unit": "console",
            "usual_s": 900,
            "count": 1,
            "recent_s": [900],
        });
        dup["rows"].as_array_mut().unwrap().push(extra);
        let at = state.doc_update(name, dup, at).await.unwrap();
        let update = reader
            .until(|u| u["status"]["refused"] == json!([name]))
            .await;
        assert_eq!(update["docs"], json!({ name: null }));

        let mut mixed = valid.clone();
        mixed["rows"][0]["count"] = json!(51);
        mixed["rows"][0]["recent_s"] = json!(vec![2400; 51]);
        mixed["rows"][1]["count"] = json!(4);
        mixed["rows"][2]["recent_s"] = json!([]);
        mixed["rows"].as_array_mut().unwrap().push(json!({
            "state": "WAITING", "usual_s": 600, "count": 1, "recent_s": [600]
        }));
        let expected = json!([mixed["rows"][0]]);
        assert_eq!(
            feed::read("doc.state.usual.v1", mixed.clone()).unwrap()["rows"],
            expected
        );
        state.doc_update(name, mixed, at).await.unwrap();
        let update = reader.until(|u| u["docs"].get(name).is_some()).await;
        assert_eq!(update["docs"][name]["rows"], expected);
        assert_eq!(update["status"]["refused"], json!([]));

        // Duplicate repo-wide rows (without unit) are refused too, also via feed::read.
        let mut dup_repo = valid;
        let extra = json!({
            "state": "CODING",
            "usual_s": 900,
            "count": 1,
            "recent_s": [900],
        });
        dup_repo["rows"].as_array_mut().unwrap().push(extra);
        assert!(feed::read("doc.state.usual.v1", dup_repo).is_err());
    })
    .await;
}

mod swept_prefix {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use futures::StreamExt;
    use hgl_ai_kit::{
        Answer, Clock, Deliveries, Doc, EventStep, Hub, Message, Place, Revision, Revisions, Seat,
        SendReceipt, Time,
        hub::{Draft, Result as HubResult, memory::MemoryClient},
    };
    use serde_json::Value;
    use tokio::sync::{Notify, oneshot};

    pub struct Race {
        pub armed: bool,
        pub calls: usize,
        pub delete: Option<(String, Revision)>,
        pub create: Option<(String, Value)>,
        pub swept_key: Option<String>,
        pub markers_dropped: usize,
        pub end_first_watch: Option<oneshot::Receiver<()>>,
    }

    pub struct SweptPrefix {
        pub inner: MemoryClient,
        pub writer: MemoryClient,
        pub prefix: &'static str,
        pub race: Arc<Mutex<Race>>,
        pub after_pair: Arc<Notify>,
    }

    impl SweptPrefix {
        async fn between_calls(&self, prefix: &str) -> bool {
            if prefix != self.prefix {
                return false;
            }
            let action = {
                let mut race = self.race.lock().unwrap();
                if !race.armed {
                    return false;
                }
                race.calls += 1;
                if race.calls == 2 {
                    race.armed = false;
                    let delete = race.delete.take();
                    let create = race.create.take();
                    if let Some((name, _)) = &delete {
                        race.swept_key = Some(name.clone());
                    }
                    Some((delete, create))
                } else {
                    None
                }
            };
            if let Some((delete, create)) = action {
                if let Some((name, rev)) = delete {
                    self.writer.doc_delete(&name, rev).await.unwrap();
                }
                if let Some((name, value)) = create {
                    self.writer.doc_create(&name, value).await.unwrap();
                }
                return true;
            }
            false
        }
    }

    #[async_trait]
    impl Hub for SweptPrefix {
        fn identity(&self) -> &str {
            self.inner.identity()
        }
        fn host(&self) -> Option<&str> {
            self.inner.host()
        }
        fn clock(&self) -> Arc<dyn Clock> {
            self.inner.clock()
        }
        async fn publish(&self, event: Draft) -> HubResult<SendReceipt> {
            self.inner.publish(event).await
        }
        async fn send_note(&self, seat: &str, note: Draft) -> HubResult<SendReceipt> {
            self.inner.send_note(seat, note).await
        }
        async fn send_note_to(&self, seat: &Seat, note: Draft) -> HubResult<SendReceipt> {
            self.inner.send_note_to(seat, note).await
        }
        async fn request(&self, request: Draft, until: Time) -> HubResult<Answer> {
            self.inner.request(request, until).await
        }
        async fn requests(&self, unit: &str) -> HubResult<Deliveries> {
            self.inner.requests(unit).await
        }
        async fn pass(&self, request: &Message, host: &str) -> HubResult<SendReceipt> {
            self.inner.pass(request, host).await
        }
        async fn answer(&self, request: &Message, body: Value) -> HubResult<()> {
            self.inner.answer(request, body).await
        }
        async fn consume(&self, durable: &str, filters: &[String]) -> HubResult<Deliveries> {
            self.inner.consume(durable, filters).await
        }
        async fn fetch(&self, id: &str) -> HubResult<Option<Message>> {
            self.inner.fetch(id).await
        }
        async fn events_tail(&self) -> HubResult<Place> {
            self.inner.events_tail().await
        }
        async fn event_next(
            &self,
            filters: &[String],
            after: &Place,
            through: &Place,
        ) -> HubResult<EventStep> {
            self.inner.event_next(filters, after, through).await
        }
        async fn settled(&self, identity: &str, durable: &str, place: &Place) -> HubResult<bool> {
            self.inner.settled(identity, durable, place).await
        }
        async fn doc_get(&self, name: &str) -> HubResult<Option<Doc>> {
            self.inner.doc_get(name).await
        }
        async fn doc_get_at(&self, name: &str, revision: Revision) -> HubResult<Option<Doc>> {
            self.inner.doc_get_at(name, revision).await
        }
        async fn doc_create(&self, name: &str, value: Value) -> HubResult<Revision> {
            self.inner.doc_create(name, value).await
        }
        async fn doc_update(
            &self,
            name: &str,
            value: Value,
            revision: Revision,
        ) -> HubResult<Revision> {
            self.inner.doc_update(name, value, revision).await
        }
        async fn doc_watch(&self, name: &str) -> HubResult<Revisions> {
            self.inner.doc_watch(name).await
        }
        async fn doc_watch_all(&self, prefix: &str) -> HubResult<Revisions> {
            let finished_pair = self.between_calls(prefix).await;
            let stream = self.inner.doc_watch_all(prefix).await?;
            let end_first = if prefix == self.prefix {
                self.race.lock().unwrap().end_first_watch.take()
            } else {
                None
            };
            let race = self.race.clone();
            let stream: Revisions = if let Some(end) = end_first {
                stream
                    .take_until(async move {
                        let _ = end.await;
                    })
                    .boxed()
            } else if prefix == self.prefix {
                stream
                    .filter_map(move |item| {
                        let race = race.clone();
                        async move {
                            if let Ok(doc) = &item
                                && doc.is_deleted()
                            {
                                let mut r = race.lock().unwrap();
                                if r.swept_key.as_deref() == Some(doc.name.as_str()) {
                                    r.markers_dropped += 1;
                                    return None;
                                }
                            }
                            Some(item)
                        }
                    })
                    .boxed()
            } else {
                stream
            };
            if finished_pair {
                self.after_pair.notify_one();
            }
            Ok(stream)
        }
        async fn doc_keys(&self, prefix: &str) -> HubResult<Vec<String>> {
            let finished_pair = self.between_calls(prefix).await;
            let keys = self.inner.doc_keys(prefix).await?;
            if finished_pair {
                self.after_pair.notify_one();
            }
            Ok(keys)
        }
    }
}

async fn run_swept_prefix_race(with_sibling: bool) {
    use std::sync::Mutex;

    use swept_prefix::{Race, SweptPrefix};
    use tokio::sync::{Notify, oneshot};

    const PREFIX: &str = "doc.state.task.";
    const KEPT: &str = "doc.state.task.hgl-ai.2449";
    const ADDED: &str = "doc.state.task.hgl-ai.2450";
    const AFTER: &str = "doc.state.task.hgl-ai.2451";

    let page = Page::new();
    let state = page.hub.connect("state");
    let task_rev = state.doc_create(TASK, building()).await.unwrap();
    if with_sibling {
        state.doc_create(KEPT, building()).await.unwrap();
    }

    let (end_tx, end_rx) = oneshot::channel();
    let race = Arc::new(Mutex::new(Race {
        armed: false,
        calls: 0,
        delete: None,
        create: None,
        swept_key: None,
        markers_dropped: 0,
        end_first_watch: Some(end_rx),
    }));
    let after_pair = Arc::new(Notify::new());
    let hub = SweptPrefix {
        inner: page.hub.connect("console"),
        writer: page.hub.connect("state"),
        prefix: PREFIX,
        race: race.clone(),
        after_pair: after_pair.clone(),
    };
    let source = feed::sources().find(|s| s.of == PREFIX).unwrap();
    let live = Live::fixed(Settings::default());
    let mut reader = page.reader();

    let follow = pin!(page.feed.follow(&hub, &live, &source));
    let test = async {
        reader
            .until(|u| u["status"]["sources"][PREFIX] == Value::Null)
            .await;
        let before_race = reader.from;
        let now = hub.clock().now();
        let initial = page.feed.since(0, now).1;
        assert_eq!(initial["docs"][TASK], building());
        if with_sibling {
            assert_eq!(initial["docs"][KEPT], building());
        }

        // Delete `TASK` and remove its deletion marker between watching and listing on reconnect.
        {
            let mut r = race.lock().unwrap();
            r.armed = true;
            r.delete = Some((TASK.to_owned(), task_rev));
            if with_sibling {
                r.create = Some((ADDED.to_owned(), building()));
            }
        }
        end_tx.send(()).unwrap();
        reader
            .until(|u| u["status"]["sources"][PREFIX].is_string())
            .await;
        after_pair.notified().await;

        // Write a follow-up document so we observe the feed after initial replay without a sleep.
        state.doc_create(AFTER, building()).await.unwrap();
        reader.until(|u| u["docs"].get(AFTER).is_some()).await;

        let now = hub.clock().now();
        let (_, delta) = page.feed.since(before_race, now);
        assert_eq!(delta["docs"].get(TASK), Some(&Value::Null));
        assert_eq!(delta["status"]["sources"][PREFIX], Value::Null);

        let (_, whole) = page.feed.since(0, now);
        assert!(whole["docs"].get(TASK).is_none());
        assert_eq!(whole["docs"][AFTER], building());
        if with_sibling {
            assert_eq!(whole["docs"][KEPT], building());
            assert_eq!(whole["docs"][ADDED], building());
        }
        assert_eq!(whole["status"]["sources"][PREFIX], Value::Null);
        assert!(
            !page
                .feed
                .check()
                .detail
                .contains(&format!("{PREFIX} is not followed"))
        );
        assert_eq!(race.lock().unwrap().markers_dropped, 1);
    };
    tokio::select! {
        () = follow => panic!("the feed ended"),
        () = test => {}
    }
}

#[tokio::test(start_paused = true)]
async fn a_swept_prefix_key_is_dropped_and_the_source_becomes_ready() {
    run_swept_prefix_race(true).await;
}

#[tokio::test(start_paused = true)]
async fn a_swept_last_prefix_key_clears_the_cache_and_marks_the_source_ready() {
    run_swept_prefix_race(false).await;
}

#[tokio::test(start_paused = true)]
async fn coordinator_wait_records_are_followed_masked_and_validated() {
    const WAIT_OK: &str = "doc.coordinator.wait.task.demo.12";
    const WAIT_BAD: &str = "doc.coordinator.wait.task.demo.13";
    let page = Page::new();
    let coordinator = page.hub.connect("coordinator");
    let mut valid = example("common/wait.v1.examples/ok/task-owed-by-a-seat.json");
    let secret = ["gh", "p_", "abcdefghijklmnop"].concat();
    valid["says"] = json!(format!("Waiting with {secret}"));
    let rev = coordinator.doc_create(WAIT_OK, valid).await.unwrap();
    let invalid = example("common/wait.v1.examples/reader-bad/owed-by-two.json");
    coordinator.doc_create(WAIT_BAD, invalid).await.unwrap();

    let mut reader = page.reader();
    page.beside(async {
        reader.until(followed).await;
        let whole = page.reader().until(|u| u["all"] == true).await;
        assert!(!whole.to_string().contains(&secret));
        assert_eq!(whole["docs"][WAIT_OK]["says"], "Waiting with [redacted]");
        assert_eq!(whole["docs"][WAIT_OK]["on"], "review");
        assert!(whole["docs"].get(WAIT_BAD).is_none());
        let refused = whole["status"]["refused"].as_array().unwrap();
        assert!(refused.iter().any(|v| v == WAIT_BAD), "{refused:?}");

        coordinator.doc_delete(WAIT_OK, rev).await.unwrap();
        let delta = reader
            .until(|u| u["docs"].get(WAIT_OK) == Some(&Value::Null))
            .await;
        assert_eq!(delta["docs"][WAIT_OK], Value::Null);
    })
    .await;
}
