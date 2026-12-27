//! The watcher that writes `doc.coordinator.accounts` (#3904).
use super::room::{assigned, roomy, waits_for};
use super::*;
use hgl_ai_coordinator::watch_accounts;
use hgl_ai_kit::clock::utc_stamp;

const DOC: &str = "doc.coordinator.accounts";
const READING: &str = "doc.usage.account.claude.000000000000";

fn seconds(n: i64) -> chrono::Duration {
    chrono::Duration::seconds(n)
}

/// The watcher of one run of the unit.
struct Watching(tokio::task::JoinHandle<()>);

impl Drop for Watching {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn start(ctx: &Ctx) -> Watching {
    let hub = ctx.hub.clone();
    Watching(tokio::spawn(async move {
        match watch_accounts(hub, Live::default(), Default::default()).await {}
    }))
}

fn writes(hub: &hgl_ai_kit::hub::memory::MemoryHub) -> Vec<Value> {
    let own = hub.writes().into_iter().filter(|w| w.name == DOC);
    own.map(|w| w.value).collect()
}

/// The `n`th write, once it is there.
async fn written(p: &Player, n: usize) -> Value {
    p.hub.until(|hub| writes(hub).len() >= n).await;
    writes(&p.hub).remove(n - 1)
}

/// Each account is open. `claude-a` has a guard, and a reading of now.
async fn open() -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 2).await;
    let now = utc_stamp(ctx.hub.clock().now());
    revise(&p, "usage", READING, |r| {
        r["observed_at"] = json!(now);
        r["collected_at"] = json!(now);
        for b in r["buckets"].as_array_mut().unwrap() {
            b.as_object_mut().unwrap().remove("resets_at");
        }
    })
    .await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["usage_dispatch"] = json!({"guards":{"claude-a":{
            "runtime":"claude","profile":"claude-a","model":"claude-opus-5-5",
            "account":"000000000000","max_age_s":1800,
            "limits":[{"scope":"all","window":"week","stop_at_pct":80}]}},
            "reservations":[]});
    })
    .await;
    (p, unit, ctx, m)
}

/// Hold the watcher in its next look, just after it read its own document.
async fn next_look(p: &Player, change: impl Future<Output = ()>) {
    let gate = p.hub.gate(&format!("get:{DOC}"));
    change.await;
    p.clock.advance(seconds(5));
    gate.reached().await;
    gate.open();
}

/// The same, and that look is over with all that it wrote: the watcher has come
/// to the one after it.
async fn looked(p: &Player, change: impl Future<Output = ()>) {
    next_look(p, change).await;
    let nothing = revise(p, "usage", READING, |r| {
        let age = r["source_age_s"].as_u64().unwrap();
        r["source_age_s"] = json!(age + 1);
    });
    next_look(p, nothing).await;
}

#[tokio::test]
async fn a_look_that_finds_nothing_new_writes_nothing() {
    let (mut p, unit, ctx, _) = open().await;
    let watching = start(&ctx);
    let first = written(&p, 1).await;
    for name in ["claude-a", "claude-b", "codex-b"] {
        assert_eq!(first["accounts"][name]["open"], true, "{first}");
    }
    // The figure moves, and what the account may do does not.
    for pct in [73, 74] {
        let change = revise(&p, "usage", READING, |r| {
            r["buckets"][1]["used_pct"] = json!(pct);
        });
        looked(&p, change).await;
    }
    assert_eq!(writes(&p.hub).len(), 1);

    // Neither does a restart, which finds what changed while it was down.
    drop(watching);
    let watching = start(&ctx);
    looked(&p, async {}).await;
    assert_eq!(writes(&p.hub).len(), 1);
    drop(watching);
    revise(&p, "usage", READING, |r| {
        r["buckets"][1]["used_pct"] = json!(81);
    })
    .await;
    let _watching = start(&ctx);
    let next = written(&p, 2).await;
    let state = &next["accounts"]["claude-a"]["models"]["claude-opus-5-5"];
    assert_eq!(state["cause"], "stop", "{next}");
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn one_look_serves_the_changes_of_five_seconds() {
    let (p, _, ctx, _) = open().await;
    let _watching = start(&ctx);
    written(&p, 1).await;
    for pct in [81, 82, 83] {
        revise(&p, "usage", READING, |r| {
            r["buckets"][1]["used_pct"] = json!(pct);
        })
        .await;
        tokio::task::yield_now().await;
    }
    assert_eq!(writes(&p.hub).len(), 1);
    p.clock.advance(seconds(5));
    let next = written(&p, 2).await.to_string();
    assert!(next.contains("all week is 83% used"), "{next}");
}

#[tokio::test]
async fn time_alone_changes_the_document() {
    type Edit = fn(&mut Value, &mut Value, [String; 2]);
    // What stands before and after each time.
    let cases: [(Edit, &[Option<&str>], i64); 5] = [
        // The reading is still good at the guard's age, and not after it.
        (|_, _, _| (), &[None, Some("unread")], 1801),
        // The same guard expires even when another login collected the reading.
        (
            |_, reading, _| {
                reading["host"] = json!("host-b");
                reading["login"] = json!("other");
            },
            &[None, Some("unread")],
            1801,
        ),
        // A reservation begins, and ends.
        (
            |rules, _, [soon, later]| {
                rules["usage_dispatch"]["reservations"] = json!([{"id":"r","seat":"controller",
                    "runtime":"claude","account":"000000000000","since":soon,"until":later}]);
            },
            &[None, Some("reserved"), None],
            600,
        ),
        // A window that was spent earlier resets.
        (
            |_, reading, [soon, _]| {
                reading["exhaustion"] = json!([{"scope":"all","window":"5h",
                    "observed_at":reading["observed_at"],"resets_at":soon}]);
            },
            &[Some("spent"), None],
            600,
        ),
        // A hold stays until the rules drop it, but its end is no promise.
        (
            |rules, _, [soon, _]| {
                rules["dispatch_hold"]["holds"] = json!([{"id":9,"by":"operator","at":soon,
                    "covers":{"kind":"account","account":"claude-a"},
                    "reason":"disk check","until":soon}]);
            },
            &[Some("hold"), Some("hold")],
            600,
        ),
    ];
    for (edit, causes, step) in cases {
        let (mut p, unit, ctx, _) = open().await;
        let now = ctx.hub.clock().now();
        let times = [step, 2 * step].map(|n| utc_stamp(now + seconds(n)));
        let hub = p.connect("usage");
        let mut reading = hub.doc_get(READING).await.unwrap().unwrap();
        revise(&p, "rules", "doc.rules.rules", |rules| {
            edit(rules, &mut reading.value, times);
        })
        .await;
        hub.doc_update(READING, reading.value, reading.revision)
            .await
            .unwrap();
        let _watching = start(&ctx);
        for (i, cause) in causes.iter().enumerate() {
            let doc = written(&p, i + 1).await;
            let state = &doc["accounts"]["claude-a"];
            assert_eq!(state["cause"], json!(cause), "{doc}");
            assert_eq!(state["open"], cause.is_none());
            p.clock.advance(seconds(step - 1));
            tokio::task::yield_now().await;
            assert_eq!(writes(&p.hub).len(), i + 1, "{cause:?}");
            p.clock.advance(seconds(1));
        }
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn an_account_that_leaves_the_rules_leaves_the_document() {
    let (p, _, ctx, _) = open().await;
    let _watching = start(&ctx);
    assert!(written(&p, 1).await["accounts"]["codex-b"].is_object());
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["accounts"].as_object_mut().unwrap().remove("codex-b");
    })
    .await;
    p.clock.advance(seconds(5));
    let next = written(&p, 2).await;
    let left: Vec<_> = next["accounts"].as_object().unwrap().keys().collect();
    assert_eq!(left, ["claude-a", "claude-b"]);
}

#[tokio::test]
async fn a_hub_that_refuses_the_write_holds_up_no_assignment() {
    let (mut p, unit, ctx, m) = open().await;
    let answering = p.answer_requests(&unit).await;
    // The hub takes its time with the write, and then refuses it.
    let gate = p.hub.gate(&format!("create:{DOC}"));
    p.hub.cut(DOC, 0);
    let _watching = start(&ctx);
    gate.reached().await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(assigned(&p), [2385]);
    assert!(writes(&p.hub).is_empty());

    // The next look tries again, and counts the worker that was bound.
    let again = p.hub.gate(&format!("create:{DOC}"));
    gate.open();
    p.clock.advance(seconds(5));
    again.reached().await;
    again.open();
    let doc = written(&p, 1).await;
    let accounts = doc["accounts"].as_object().unwrap().values();
    let workers: u64 = accounts.map(|a| a["workers"].as_u64().unwrap()).sum();
    // Two of them are the control seats.
    assert_eq!(workers, 3, "{doc}");
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// A turn that ended on its allowance spends the account before a reading does.
#[tokio::test]
async fn a_turn_that_ran_out_closes_its_account() {
    let (p, _, ctx, _) = open().await;
    let _watching = start(&ctx);
    written(&p, 1).await;
    let ended = utc_stamp(ctx.hub.clock().now() + seconds(1));
    let list = json!({"waits":[],"ran_out":{"claude-a":ended}});
    let name = "doc.coordinator.allowances";
    ctx.hub.doc_create(name, list).await.unwrap();
    p.clock.advance(seconds(5));
    let next = written(&p, 2).await;
    assert_eq!(next["accounts"]["claude-a"]["cause"], "spent", "{next}");
}

#[tokio::test]
async fn a_legacy_quota_end_also_applies_to_a_shared_reading() {
    let (p, _, ctx, _) = open().await;
    revise(&p, "usage", READING, |r| {
        r["host"] = json!("host-b");
        r["login"] = json!("other");
    })
    .await;
    let ended = utc_stamp(ctx.hub.clock().now());
    let list = json!({"waits":[],"ran_out":{"claude-a":ended}});
    ctx.hub
        .doc_create("doc.coordinator.allowances", list)
        .await
        .unwrap();
    let _watching = start(&ctx);
    let doc = written(&p, 1).await;
    assert_eq!(doc["accounts"]["claude-a"]["cause"], "spent", "{doc}");
}

/// The figures stay good, and another host's login of the name does not count.
#[tokio::test]
async fn a_login_that_is_signed_out_closes_its_account_until_the_sign_in() {
    let (mut p, unit, ctx, _) = open().await;
    let _watching = start(&ctx);
    written(&p, 1).await;
    for (seq, host, name) in [(10, "host-z", "claude-b"), (11, "host-a", "claude-a")] {
        let out = read_login(seq, host, name, false);
        assert_eq!(dispatch().handle(&ctx, &out).await, Handled::Done);
    }
    p.clock.advance(seconds(5));
    let doc = written(&p, 2).await;
    let account = &doc["accounts"]["claude-a"];
    assert_eq!(account["open"], false, "{doc}");
    assert_eq!(account["cause"], "signed-out", "{doc}");
    assert_eq!(account.get("until"), None);
    assert_eq!(doc["accounts"]["claude-b"]["open"], true, "{doc}");

    let back = read_login(12, "host-a", "claude-a", true);
    assert_eq!(dispatch().handle(&ctx, &back).await, Handled::Done);
    p.clock.advance(seconds(5));
    let doc = written(&p, 3).await;
    assert_eq!(doc["accounts"]["claude-a"]["open"], true, "{doc}");
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_host_that_does_not_answer_closes_its_accounts_as_the_picker_does() {
    const BINDS: &str = "doc.coordinator.binds";
    let (mut p, unit, ctx, m) = open().await;
    let _watching = start(&ctx);
    written(&p, 1).await;
    let now = ctx.hub.clock().now();
    let (since, at) = (now.to_rfc3339(), (now + seconds(300)).to_rfc3339());
    let ask = |issue: u64, host: &str| {
        json!({"repo":"hgl-ai","issue":issue,"trigger":1,"since":since,"at":at,
            "unanswered":true,"host":host})
    };
    let asks = json!({"asks":[ask(66, "host-a"), ask(77, "host-b")]});
    let listed = ctx.hub.doc_create(BINDS, asks).await.unwrap();
    p.clock.advance(seconds(5));
    let doc = written(&p, 2).await;
    for (name, account) in doc["accounts"].as_object().unwrap() {
        let host = account["host"].as_str().unwrap();
        let why = format!("the bridge of {host} does not answer");
        for state in account["models"].as_object().unwrap().values() {
            assert_eq!(state["open"], false, "{name}: {doc}");
        }
        assert_eq!(account["cause"], "hold", "{name}: {doc}");
        assert_eq!(account["detail"], why);
        assert_eq!(account.get("until"), None);
    }
    // Another task is refused for the same.
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(assigned(&p), Vec::<u64>::new());
    assert_eq!(waits_for(&p), ["hold"]);

    // Host B answers.
    let asks = json!({"asks":[ask(66, "host-a")]});
    ctx.hub.doc_update(BINDS, asks, listed).await.unwrap();
    p.clock.advance(seconds(5));
    let doc = written(&p, 3).await;
    assert_eq!(doc["accounts"]["codex-b"]["open"], true, "{doc}");
    assert_eq!(doc["accounts"]["claude-a"]["open"], false, "{doc}");
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}
