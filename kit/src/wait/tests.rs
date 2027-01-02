use serde_json::json;

use super::*;
use crate::Clock;
use crate::hub::memory::MemoryHub;

fn at(seconds: i64) -> Time {
    crate::ScriptedClock::at_epoch().now() + Duration::seconds(seconds)
}

fn task() -> Item {
    Item::Task {
        repo: "demo.io".into(),
        issue: 12,
    }
}

fn fixture(item: Item) -> Wait {
    Wait {
        item,
        on: "review".into(),
        says: "The reviewer owes a verdict.".into(),
        owed_by: Debtor::Owner,
        since: at(0),
        until: at(3600),
        then: Then::Alarm,
        tries: 0,
        way: None,
    }
}

#[tokio::test]
async fn put_keeps_a_retry_and_clear_is_idempotent() {
    let (memory, _clock) = MemoryHub::scripted();
    let hub = memory.connect("demo");
    let original = Wait {
        since: at(0) + Duration::milliseconds(123),
        until: at(3600) + Duration::milliseconds(456),
        ..fixture(task())
    };
    let name = "doc.demo.wait.task.demo_2eio.12";
    put(&hub, "demo", &original).await.unwrap();
    let first = hub.doc_get(name).await.unwrap().unwrap();
    assert_eq!(first.value["owed_by"], json!({"owner": {}}));
    assert_eq!(first.value["since"], "20261218T000000Z");

    put(&hub, "demo", &original).await.unwrap();
    assert_eq!(
        hub.doc_get(name).await.unwrap().unwrap().revision,
        first.revision
    );

    let retry = Wait {
        since: at(50),
        until: at(7200),
        tries: 50,
        ..original.clone()
    };
    put(&hub, "demo", &retry).await.unwrap();
    assert_eq!(
        list(&hub, "demo", 2).await.unwrap(),
        [Wait {
            since: at(0),
            tries: 1,
            ..retry.clone()
        }]
    );
    let retried = hub.doc_get(name).await.unwrap().unwrap();
    let repeated = Wait {
        since: at(60),
        tries: 0,
        ..retry.clone()
    };
    put(&hub, "demo", &repeated).await.unwrap();
    assert_eq!(
        hub.doc_get(name).await.unwrap().unwrap().revision,
        retried.revision
    );

    let replacement = Wait {
        owed_by: Debtor::Operator,
        since: at(100),
        tries: 9,
        ..retry
    };
    put(&hub, "demo", &replacement).await.unwrap();
    assert_eq!(list(&hub, "demo", 1).await.unwrap(), [replacement]);
    clear(&hub, "demo", &original.item).await.unwrap();
    clear(&hub, "demo", &original.item).await.unwrap();
    assert!(list(&hub, "demo", 1).await.unwrap().is_empty());
}

#[tokio::test]
async fn put_refuses_a_record_outside_the_contract() {
    let (memory, _clock) = MemoryHub::scripted();
    let hub = memory.connect("demo");
    let invalid = Wait {
        on: "two words".into(),
        ..fixture(task())
    };
    assert!(put(&hub, "demo", &invalid).await.is_err());
    assert!(
        hub.doc_get("doc.demo.wait.task.demo_2eio.12")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_retry_count_stays_at_its_maximum() {
    let (memory, _clock) = MemoryHub::scripted();
    let hub = memory.connect("demo");
    let first = Wait {
        tries: u32::MAX,
        ..fixture(task())
    };
    put(&hub, "demo", &first).await.unwrap();
    let retry = Wait {
        until: at(7200),
        tries: 0,
        ..first
    };
    put(&hub, "demo", &retry).await.unwrap();
    assert_eq!(list(&hub, "demo", 1).await.unwrap()[0].tries, u32::MAX);
}

#[test]
fn item_keys_and_debtors_match_the_contract() {
    for (item, key) in [
        (task(), "task.demo_2eio.12"),
        (
            Item::Pull {
                repo: "demo".into(),
                pr: 40,
            },
            "pull.demo.40",
        ),
        (
            Item::Message {
                id: "evt_2.f".into(),
            },
            "message.evt_5f2_2ef",
        ),
        (
            Item::Pass {
                repo: "demo".into(),
            },
            "pass.demo",
        ),
    ] {
        assert_eq!(item.key().unwrap(), key);
    }
    let seat = Seat::Control {
        name: "architect".into(),
    };
    for (debtor, wire) in [
        (Debtor::Owner, json!({"owner": {}})),
        (Debtor::Operator, json!({"operator": {}})),
        (
            Debtor::Unit {
                name: "builder".into(),
                host: Some("host-b".into()),
            },
            json!({"unit": {"name": "builder", "host": "host-b"}}),
        ),
        (
            Debtor::Seat(seat),
            json!({"seat": {"kind": "control", "name": "architect"}}),
        ),
    ] {
        let encoded = serde_json::to_value(&debtor).unwrap();
        assert_eq!(encoded, wire);
        assert_eq!(serde_json::from_value::<Debtor>(encoded).unwrap(), debtor);
    }
}

#[test]
fn wait_records_match_every_contract_example() {
    for (kind, good) in [("ok", true), ("bad", false), ("reader-bad", false)] {
        let dir = crate::testing::data::contracts()
            .join("common")
            .join(format!("wait.v1.examples/{kind}"));
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let read = decode(value.clone());
            assert_eq!(read.is_ok(), good, "{}", path.display());
            if good {
                assert_eq!(serde_json::to_value(read.unwrap()).unwrap(), value);
            }
        }
    }
    let unknown = Item::Other(json!({"release": {"unit": "kit", "version": "3.2.0"}}));
    assert!(unknown.key().is_err());
}

#[test]
fn limits_have_defaults_and_read_the_wait_rows() {
    let defaults = Limits::of(&json!({}));
    assert_eq!(defaults.grace, Duration::minutes(5));
    assert_eq!(defaults.unnamed, Duration::minutes(15));
    assert_eq!(defaults.oldest_default, Duration::days(1));
    assert!(defaults.oldest.is_empty());

    let limits = Limits::of(&json!({"stall_limits": {"wait": {
        "grace": "10s",
        "unnamed": "20m",
        "oldest": {"review": "2h", "landing": "bad", "default": "3d"}
    }}}));
    assert_eq!(limits.grace, Duration::seconds(10));
    assert_eq!(limits.unnamed, Duration::minutes(20));
    assert_eq!(limits.oldest.len(), 1);
    assert_eq!(limits.until("review", at(0)), at(7200));
    assert_eq!(limits.until("landing", at(0)), at(3 * 86400));
}

#[test]
fn overdue_distinguishes_missing_late_and_old() {
    let limits = Limits {
        grace: Duration::seconds(10),
        oldest: [(String::from("review"), Duration::seconds(100))].into(),
        ..Limits::default()
    };
    let old = Wait {
        since: at(0),
        until: at(1000),
        ..fixture(task())
    };
    let late = Wait {
        item: Item::Pass {
            repo: "demo".into(),
        },
        on: "landing".into(),
        since: at(0),
        until: at(50),
        ..fixture(task())
    };
    let fresh = Wait {
        item: Item::Message { id: "m".into() },
        since: at(0),
        until: at(61),
        ..fixture(task())
    };
    let missing = Item::Pull {
        repo: "demo".into(),
        pr: 40,
    };
    let open = [old.item.clone(), late.item.clone(), missing.clone()];
    assert!(
        overdue(
            std::slice::from_ref(&fresh.item),
            std::slice::from_ref(&fresh),
            &limits,
            at(61)
        )
        .is_empty()
    );
    assert_eq!(
        overdue(&open, &[old.clone(), late.clone()], &limits, at(101)),
        [
            Overdue::Unnamed(missing),
            Overdue::Old(old),
            Overdue::Late(late),
        ]
    );
}
