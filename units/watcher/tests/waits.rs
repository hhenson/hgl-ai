//! An overdue `wait.v1` record of any unit is one stall until the record is gone.

use std::sync::Arc;

use chrono::TimeDelta;
use hgl_ai_kit::clock::{ScriptedClock, parse_stamp, utc_stamp};
use hgl_ai_kit::command::WithValue;
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::wait::{self, Debtor, Item, Then, Wait};
use hgl_ai_kit::{Clock, Draft, Handled, Hub, Message, Running};
use hgl_ai_watcher::{command, schema, service};
use serde_json::json;

const LATE: &str = "wait:coordinator:task.my_2erepo.12";
const OLD: &str = "wait:lander:pull.demo.40";
const WAY: &str = "hgl-ai land override merge my.repo#40 --reason TEXT";

/// A wait of an hour, which ends `left` minutes from now.
fn wait(clock: &ScriptedClock, item: Item, left: i64) -> Wait {
    let until = clock.now() + TimeDelta::minutes(left);
    Wait {
        item,
        on: "landing".into(),
        says: "It waits for the lander.".into(),
        owed_by: Debtor::Unit {
            name: "lander".into(),
            host: None,
        },
        since: until - TimeDelta::hours(1),
        until,
        then: Then::Retry,
        tries: 2,
        way: Some(WAY.into()),
    }
}

async fn tick(mem: &MemoryHub, clock: &ScriptedClock, running: &mut Running, id: &str) {
    let now = clock.now();
    let body = json!({
        "schedule": "watch", "seq": 1, "due": utc_stamp(now),
        "not_after": utc_stamp(now + TimeDelta::minutes(5)),
    });
    let draft = Draft::new("evt.scheduler.tick", body).id(id);
    mem.connect("scheduler").publish(draft).await.unwrap();
    let seen = running
        .wait(|s| s.stuck.is_some() || s.handled.iter().any(|(_, done, _)| done == id))
        .await;
    let done = |(_, done, how): &(_, String, Handled)| done == id && *how == Handled::Done;
    assert!(seen.handled.iter().any(done), "{id}: {:?}", seen.stuck);
}

fn sent(mem: &MemoryHub, subject: &str) -> Vec<Message> {
    let stored = mem.stored();
    let of = stored.iter().filter(|m| m.subject == subject);
    of.map(|m| m.decode().unwrap()).collect()
}

#[tokio::test]
async fn an_overdue_record_is_one_stall_until_it_is_gone() {
    let clock = ScriptedClock::new(parse_stamp("20270102T120000Z").unwrap());
    let mem = MemoryHub::new(Arc::new(clock.clone()));
    let rules = mem.connect("rules");
    let first = rules
        .doc_create("doc.rules.rules", json!({}))
        .await
        .unwrap();
    let (coordinator, lander) = (mem.connect("coordinator"), mem.connect("lander"));
    let task = Item::Task {
        repo: "my.repo".into(),
        issue: 12,
    };
    let late = wait(&clock, task, -1);
    wait::put(&coordinator, "coordinator", &late).await.unwrap();
    let pull = Item::Pull {
        repo: "demo".into(),
        pr: 40,
    };
    let held = wait(&clock, pull, 30);
    wait::put(&lander, "lander", &held).await.unwrap();
    let watcher = Arc::new(mem.connect("watcher"));
    let mut running = service::start(watcher.clone()).await.unwrap();

    // The kit's grace of five minutes holds until the rules have another.
    tick(&mem, &clock, &mut running, "in-grace").await;
    assert!(sent(&mem, "evt.watcher.stall").is_empty());
    let limits = json!({"stall_limits": {"wait": {"grace": "30s", "oldest": {"landing": "65m"}}}});
    rules
        .doc_update("doc.rules.rules", limits, first)
        .await
        .unwrap();
    for id in ["overdue", "again"] {
        tick(&mem, &clock, &mut running, id).await;
    }
    let stalls = sent(&mem, "evt.watcher.stall");
    assert_eq!(stalls.len(), 1);
    let (env, body) = (&stalls[0].env, &stalls[0].body);
    let expected = json!({
        "kind": "wait_overdue", "key": LATE, "unit": "coordinator", "cause": "late",
        "item": {"task": {"repo": "my.repo", "issue": 12}},
        "on": "landing", "says": "It waits for the lander.",
        "owed_by": {"unit": {"name": "lander"}},
        "since": "20270102T105900Z", "until": "20270102T115900Z", "way": WAY,
        "limit": {"name": "wait.grace", "seconds": 30},
    });
    assert_eq!(*body, expected);
    assert!(schema::accepts("evt.watcher.stall.v10", body));
    let about = env.about.as_ref().unwrap();
    assert_eq!(
        (about.repo.as_deref(), about.issue),
        (Some("my.repo"), Some(12))
    );

    // Both are older than 65 minutes now, which goes before a late `until`.
    clock.advance(TimeDelta::minutes(40));
    let failed = command::run_check(watcher.as_ref()).await.err();
    let failed = failed.expect("two waits are overdue");
    let found = failed.downcast_ref::<WithValue>().unwrap().value.clone();
    let of = |name: &str| [0, 1].map(|n| found[n][name].clone());
    assert_eq!(of("key"), [LATE, OLD]);
    assert_eq!(of("cause"), ["old", "old"]);
    assert_eq!(found[1]["limit"]["name"], "wait.oldest.landing");

    // A record that cannot be read ends not its own incident and holds no other one. Those
    // of a kind that is not known here go by their names, however long their values are.
    let name = "doc.coordinator.wait.task.my_2erepo.12";
    let record = coordinator.doc_get(name).await.unwrap().unwrap();
    let broken = coordinator.doc_update(name, json!({}), record.revision);
    let broken = broken.await.unwrap();
    for n in ["1", "2"] {
        let mut other = record.value.clone();
        other["item"] = json!({"release": {"unit": "kit".repeat(200), "version": n}});
        let name = format!("doc.coordinator.wait.release.kit.{n}");
        coordinator.doc_create(&name, other).await.unwrap();
    }
    tick(&mem, &clock, &mut running, "unread").await;
    assert!(sent(&mem, "evt.watcher.cleared").is_empty());
    let stalls = sent(&mem, "evt.watcher.stall");
    let keys: Vec<_> = stalls[1..].iter().map(|m| &m.body["key"]).collect();
    let others = ["1", "2"].map(|n| format!("wait:coordinator:release.kit.{n}"));
    assert_eq!(keys, [&others[0], &others[1], OLD]);

    coordinator.doc_delete(name, broken).await.unwrap();
    tick(&mem, &clock, &mut running, "gone").await;
    let over = sent(&mem, "evt.watcher.cleared");
    assert_eq!(over.len(), 1);
    assert_eq!(over[0].body["key"], LATE);
    assert_eq!(over[0].body["event"], env.id);
    running.stop().await.unwrap();
}
