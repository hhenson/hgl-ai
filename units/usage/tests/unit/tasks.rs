//! What a task has cost so far (hgl-ai#2979), with the contracts' examples as input.

use std::sync::Arc;

use futures::StreamExt;
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::{Ctx, Draft, Handled, Hub, Message, Unit};
use hgl_ai_usage::run::ProviderTurnUsage;
use hgl_ai_usage::task::{Missed, Task, count_history};
use hgl_ai_usage::{UsageService, schema};
use serde_json::{Value, json};

use super::fixture;

#[path = "../support/inputs.rs"]
pub mod inputs;

const RECORD: &str = "doc.usage.task.demo.12";

fn example(path: &str) -> Value {
    let whole: Value = serde_json::from_str(&inputs::CONTRACTS[path]).unwrap();
    whole["body"].clone()
}

fn run(name: &str) -> Value {
    example(&format!("roles/evt.roles.run.v2.examples/ok/{name}.json"))
}

fn worker(role: &str) -> Value {
    json!({"kind": "worker", "role": role, "repo": "demo", "issue": 12})
}

/// A run of `role` under binding `number`, with its tokens.
fn run_of(role: &str, number: u64, input: Value, output: Value) -> Value {
    let mut body = run("v3-binding-1");
    body["seat"] = worker(role);
    body["binding"] = json!(number);
    body["input_tokens"] = input;
    body["output_tokens"] = output;
    body
}

fn bound(role: &str, number: u64, account: &str, model: &str) -> Value {
    let mut body = example("bridge/evt.bridge.seat.v1.examples/ok/bound.json");
    body["host"] = json!("host-a");
    body["seat"] = worker(role);
    body["account"] = json!(account);
    body["model"] = json!(model);
    body["binding"] = json!({"number": number, "host": "host-a", "account": account,
        "model": model, "level": "full"});
    body
}

/// Publish `body` as the bridge of its host, and read it back from its place.
async fn publish(bus: &MemoryHub, id: &str, body: Value) -> Message {
    bus.unit("bridge", "bridge", true);
    bus.grant("bridge", "evt.roles.>");
    let (kind, v) = match body.get("state") {
        Some(_) => ("evt.bridge.seat", 1),
        None => ("evt.roles.run", 2),
    };
    let bridge = bus.connect(&format!("bridge.{}", body["host"].as_str().unwrap()));
    bridge
        .publish(Draft::new(kind, body).v(v).id(id))
        .await
        .unwrap();
    bridge.fetch(id).await.unwrap().unwrap()
}

async fn give(
    bus: &MemoryHub,
    svc: &UsageService,
    ctx: &Ctx,
    id: &str,
    body: Value,
) -> (Message, Handled) {
    let msg = publish(bus, id, body).await;
    let handled = svc.handle(ctx, &msg).await;
    (msg, handled)
}

/// Every `evt.usage.cost` on the hub, in order.
fn costs(bus: &MemoryHub) -> Vec<Message> {
    let stored = bus.stored().into_iter();
    let costs: Vec<_> = stored
        .filter(|s| s.subject == "evt.usage.cost")
        .map(|s| s.decode().unwrap())
        .collect();
    for cost in &costs {
        assert!(schema::accepts("evt.usage.cost.v1", &cost.body));
        let about = cost.env.about.as_ref().unwrap();
        assert_eq!(
            json!({"repo": about.repo, "issue": about.issue}),
            cost.body["task"]
        );
    }
    costs
}

fn tokens(input: u64, output: u64) -> Value {
    json!({"input_tokens": input, "output_tokens": output})
}

/// A login that comes back under binding 3 is counted apart from its binding 1, and the
/// last event alone has the final reviewer, the control topic and the exact totals.
#[tokio::test]
async fn the_last_event_has_each_binding_and_the_full_totals() {
    let (bus, _, svc, ctx) = fixture();
    let model = "claude-opus-5-5";
    let given = [
        ("b1", bound("impl", 1, "claude-a", model)),
        ("r1", run("v3-binding-1")),
        ("b2", bound("impl", 2, "claude-b", model)),
        ("r2", run("v3-binding-2-other-account")),
        ("b3", bound("impl", 3, "claude-a", model)),
        ("r3", run("v3-binding-3-back-on-the-first-account")),
        ("r4", run_of("impl", 3, json!(7), json!(5))),
        ("b4", bound("review-final", 1, "codex-b", "gpt-6.2-sol")),
        ("r5", run_of("review-final", 1, json!(40_100), json!(5_100))),
        ("r6", run("v3-topic")),
    ];
    let mut messages = Vec::new();
    for (id, body) in given {
        let (msg, handled) = give(&bus, &svc, &ctx, id, body).await;
        assert_eq!(handled, Handled::Done, "{id}");
        messages.push(msg);
    }
    let said = costs(&bus);
    // One for each run: a binding without one has no figure.
    assert_eq!(said.len(), 6);
    let binding = |number: u64, account: &str, cost: Value| {
        json!({"number": number, "host": "host-a", "account": account, "model": model,
            "cost": cost})
    };
    let whole = json!({
        "task": {"repo": "demo", "issue": 12},
        "cost": tokens(520_107, 30_705),
        "workers": [
            {
                "worker": worker("impl"),
                "cost": tokens(360_007, 19_205),
                "bindings": [
                    binding(1, "claude-a", tokens(120_000, 6_400)),
                    binding(2, "claude-b", tokens(120_000, 6_400)),
                    binding(3, "claude-a", tokens(120_007, 6_405)),
                ],
            },
            {
                "worker": worker("review-final"),
                "cost": tokens(40_100, 5_100),
                "bindings": [{"number": 1, "host": "host-a", "account": "codex-b",
                    "model": "gpt-6.2-sol", "cost": tokens(40_100, 5_100)}],
            },
        ],
        "control": [{
            "seat": {"kind": "topic", "name": "designer", "repo": "demo", "issue": 12},
            "cost": tokens(120_000, 6_400),
        }],
    });
    assert_eq!(said.last().unwrap().body, whole);

    // All of it again, to a service that started anew, and once more at other places.
    let again = UsageService::default();
    for msg in &mut messages {
        assert_eq!(again.handle(&ctx, msg).await, Handled::Done);
        msg.place.seq += 1000;
        assert_eq!(again.handle(&ctx, msg).await, Handled::Done);
    }
    assert_eq!(costs(&bus).len(), 6);

    // The same events in another order come to the same whole.
    let (other, _, svc, ctx) = fixture();
    for msg in messages.iter().rev() {
        assert_eq!(svc.handle(&ctx, msg).await, Handled::Done);
    }
    assert_eq!(costs(&other).last().unwrap().body, whole);
}

#[tokio::test]
async fn a_run_before_its_binding_is_kept_and_not_guessed() {
    let (bus, hub, svc, ctx) = fixture();
    give(
        &bus,
        &svc,
        &ctx,
        "b1",
        bound("impl", 1, "claude-a", "claude-opus-5-5"),
    )
    .await;
    give(&bus, &svc, &ctx, "r1", run("v3-binding-1")).await;
    // The same model, and no word yet of its login.
    let (_, handled) = give(&bus, &svc, &ctx, "r2", run("v3-binding-2-other-account")).await;
    assert_eq!(handled, Handled::Done);
    let said = costs(&bus);
    assert_eq!(said.len(), 1);
    assert_eq!(said[0].body["cost"], tokens(120_000, 6_400));
    let held = hub.doc_get(RECORD).await.unwrap().unwrap().value;
    assert_eq!(
        held["workers"]["impl"]["2"],
        json!({"runs": {"r2": [120_000, 6_400]}})
    );

    let late = bound("impl", 2, "claude-b", "claude-opus-5-5");
    give(&bus, &svc, &ctx, "b2", late).await;
    let said = costs(&bus);
    assert_eq!(said.len(), 2);
    assert_eq!(said[1].body["cost"], tokens(240_000, 12_800));
    assert_eq!(
        said[1].body["workers"][0]["bindings"][1]["account"],
        "claude-b"
    );
}

/// A stop before the record, between the record and the event, and after the event.
#[tokio::test]
async fn a_restart_around_publication_counts_once() {
    for (n, (cut, said_before)) in [(RECORD, 0), ("evt.usage.cost", 0), ("", 1)]
        .into_iter()
        .enumerate()
    {
        let (bus, _, svc, ctx) = fixture();
        let binding = bound("impl", 1, "claude-a", "claude-opus-5-5");
        give(&bus, &svc, &ctx, "b1", binding).await;
        if !cut.is_empty() {
            bus.cut(cut, 0);
        }
        let (msg, handled) = give(&bus, &svc, &ctx, "r1", run("v3-binding-1")).await;
        assert_eq!(
            matches!(handled, Handled::Stuck(_)),
            !cut.is_empty(),
            "case {n}: {handled:?}"
        );
        assert_eq!(costs(&bus).len(), said_before, "case {n}");
        let restarted = UsageService::default();
        assert_eq!(restarted.handle(&ctx, &msg).await, Handled::Done);
        let said = costs(&bus);
        assert_eq!(said.len(), 1, "case {n}");
        assert_eq!(said[0].body["cost"], tokens(120_000, 6_400));
    }
}

/// Neither names its task in its body. The legacy one's envelope and seat do, and are
/// not read for it.
#[tokio::test]
async fn a_bare_control_or_legacy_run_charges_no_task() {
    let (bus, hub, svc, ctx) = fixture();
    for name in ["run", "unknown-tokens", "v3-control-no-task"] {
        let (_, handled) = give(&bus, &svc, &ctx, name, run(name)).await;
        assert_eq!(handled, Handled::Done, "{name}");
    }
    assert!(costs(&bus).is_empty());
    assert!(hub.doc_keys("doc.usage.task.").await.unwrap().is_empty());
}

#[tokio::test]
async fn an_unknown_reading_stays_unknown() {
    let (bus, hub, svc, ctx) = fixture();
    let binding = bound("impl", 1, "claude-a", "claude-opus-5-5");
    give(&bus, &svc, &ctx, "b1", binding).await;
    let runs = [
        ("r1", Value::Null, Value::Null),
        ("r2", json!(10), Value::Null),
        ("r3", json!(0), json!(3)),
    ];
    for (id, input, output) in runs {
        assert!(costs(&bus).is_empty(), "before {id}: no zero is stated");
        give(&bus, &svc, &ctx, id, run_of("impl", 1, input, output)).await;
    }
    let said = costs(&bus);
    assert_eq!(said.len(), 1);
    assert_eq!(said[0].body["cost"], tokens(10, 3));
    let held = hub.doc_get(RECORD).await.unwrap().unwrap().value;
    assert_eq!(
        held["workers"]["impl"]["1"]["runs"],
        json!({"r1": [null, null], "r2": [10, null], "r3": [0, 3]})
    );
}

#[tokio::test]
async fn what_does_not_fit_its_task_or_binding_is_refused() {
    let (bus, _, svc, ctx) = fixture();
    let first = bound("impl", 1, "claude-a", "claude-opus-5-5");
    give(&bus, &svc, &ctx, "b1", first).await;

    let mut other_task = run("v3-binding-1");
    other_task["task"]["issue"] = json!(13);
    let mut no_login = bound("impl", 2, "claude-a", "claude-opus-5-5");
    no_login["binding"] = json!({"number": 2, "host": "host-a"});
    let pin_login = bound("pin", 1, "claude-a", "claude-opus-5-5");
    let mut elsewhere = bound("impl", 2, "claude-a", "claude-opus-5-5");
    elsewhere["binding"]["host"] = json!("host-b");
    let restated = bound("impl", 1, "claude-b", "claude-opus-5-5");
    let too_many = run_of("impl", 1, json!(u64::MAX), json!(1));
    give(
        &bus,
        &svc,
        &ctx,
        "r1",
        run_of("impl", 1, json!(1), json!(1)),
    )
    .await;
    for (id, body) in [
        ("other-task", other_task),
        ("no-login", no_login),
        ("pin-login", pin_login),
        ("elsewhere", elsewhere),
        ("restated", restated),
        ("too-many", too_many),
    ] {
        let (_, handled) = give(&bus, &svc, &ctx, id, body).await;
        assert!(matches!(handled, Handled::Refused(_)), "{id}: {handled:?}");
    }
    // Another host's bridge.
    let mut msg = publish(&bus, "r2", run("v3-binding-1")).await;
    msg.env.sender = "bridge.host-b".into();
    let handled = svc.handle(&ctx, &msg).await;
    assert_eq!(handled, Handled::Refused("wrong bridge host".into()));
    let said = costs(&bus);
    assert_eq!(said.len(), 1);
    assert_eq!(said[0].body["cost"], tokens(1, 1));
}

/// From v2's `provider_turn_gets_private_environment_and_session` (`crates/roles`): one
/// provider turn is one usage, with its provider and its tokens. Here the running
/// service is given it.
#[tokio::test]
async fn a_played_provider_turn_is_counted_once() {
    let (bus, hub, _, _) = fixture();
    let mut turn = run_of("impl", 1, json!(11_000), json!(2));
    turn["provider"] = json!("demo");
    turn["family"] = json!("provider-vendor");
    let read: ProviderTurnUsage = serde_json::from_value(turn.clone()).unwrap();
    read.validate().unwrap();
    assert_eq!(read.provider, "demo");
    assert_eq!(
        (read.input_tokens, read.output_tokens),
        (Some(11_000), Some(2))
    );
    let bad = |field: &str, value: &str| {
        let mut turn = turn.clone();
        turn[field] = json!(value);
        let read: ProviderTurnUsage = serde_json::from_value(turn).unwrap();
        assert!(read.validate().is_err(), "{field} {value}");
    };
    bad("account", "claude-a");
    bad("provider", "Demo");
    bad("at", "20261319T100000Z");

    let mut running = hgl_ai_usage::start(Arc::new(hub.clone())).await.unwrap();
    let binding = bound("impl", 1, "claude-a", "demo-model");
    publish(&bus, "b1", binding).await;
    let msg = publish(&bus, "r1", turn).await;
    let status = running
        .wait(|s| s.handled.iter().any(|(_, id, _)| *id == msg.env.id))
        .await;
    assert!(status.handled.iter().all(|(_, _, h)| *h == Handled::Done));
    running.stop().await.unwrap();
    let said = costs(&bus);
    assert_eq!(said.len(), 1);
    let row = &said[0].body["workers"][0]["bindings"][0];
    assert_eq!(row["cost"], tokens(11_000, 2));
    // The login and model of the binding, not the fingerprint and model of the run.
    assert_eq!(
        (&row["account"], &row["model"]),
        (&json!("claude-a"), &json!("demo-model"))
    );
}

/// The unit's durable had passed the bindings and runs by before usage read them.
#[tokio::test]
async fn runs_from_before_the_upgrade_are_counted_at_the_first_start() {
    let (bus, hub, _, _) = fixture();
    let binding = bound("impl", 1, "claude-a", "claude-opus-5-5");
    publish(&bus, "b1", binding).await;
    publish(&bus, "r1", run("v3-binding-1")).await;
    let kinds = ["evt.bridge.seat".to_owned(), "evt.roles.run".to_owned()];
    let mut passed = hub.consume("usage", &kinds).await.unwrap();
    for _ in 0..2 {
        passed.next().await.unwrap().unwrap().ack().await.unwrap();
    }
    drop(passed);

    // Stopped before it is done, the first start is made again.
    bus.cut("doc.usage.task-history", 0);
    assert!(
        hgl_ai_usage::start(Arc::new(hub.clone())).await.is_err(),
        "the marker was not written"
    );
    for _ in 0..2 {
        let running = hgl_ai_usage::start(Arc::new(hub.clone())).await.unwrap();
        running.stop().await.unwrap();
        let said = costs(&bus);
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].body["cost"], tokens(120_000, 6_400));
    }
}

/// The effort is the binding's own, where its statement gives one.
#[tokio::test]
async fn a_binding_keeps_the_effort_that_was_stated() {
    let (bus, _, svc, ctx) = fixture();
    let stated = example("bridge/evt.bridge.seat.v1.examples/ok/bound-with-effort.json");
    give(&bus, &svc, &ctx, "b2", stated).await;
    let mut too_long = bound("review-final", 3, "codex-b", "gpt-6.2-sol");
    too_long["effort"] = json!("x".repeat(129));
    give(&bus, &svc, &ctx, "b3", too_long).await;
    let silent = bound("review-final", 4, "codex-b", "gpt-6.2-sol");
    give(&bus, &svc, &ctx, "b4", silent).await;
    for number in 2..=4 {
        let body = run_of("review-final", number, json!(1), json!(1));
        let (_, handled) = give(&bus, &svc, &ctx, &format!("r{number}"), body).await;
        assert_eq!(handled, Handled::Done);
    }
    let said = costs(&bus);
    let bindings = &said.last().unwrap().body["workers"][0]["bindings"];
    assert_eq!(bindings[0]["effort"], "xhigh");
    assert_eq!(bindings[0]["host"], "host-b");
    for silent in [&bindings[1], &bindings[2]] {
        assert_eq!(silent["cost"], tokens(1, 1));
        assert!(silent.get("effort").is_none());
    }
}

/// A binding's statement that has aged out, or cannot be read, leaves its runs in no
/// figure. The count says so.
#[tokio::test]
async fn the_history_names_what_it_missed() {
    let (bus, hub, _, _) = fixture();
    let model = "claude-opus-5-5";
    let aged = publish(&bus, "b1", bound("impl", 1, "claude-a", model)).await;
    publish(&bus, "r1", run("v3-binding-1")).await;
    bus.remove(&aged.place);
    bus.inject("evt.bridge.seat", b"{}".to_vec());
    publish(&bus, "r2", run("v3-binding-2-other-account")).await;
    // Its statement comes after the run, which is no miss; nor is a topic's.
    publish(&bus, "r3", run("v3-binding-3-back-on-the-first-account")).await;
    publish(&bus, "b3", bound("impl", 3, "claude-a", model)).await;
    publish(&bus, "t1", run("v3-topic")).await;

    let task = Task {
        repo: "demo".into(),
        issue: 12,
    };
    let unbound = [1, 2].map(|number| (task.clone(), "impl".to_owned(), number));
    let missed = Missed {
        gone: 1,
        unread: 1,
        unbound: unbound.into(),
    };
    assert_eq!(count_history(&hub).await.unwrap(), Some(missed));
    assert_eq!(count_history(&hub).await.unwrap(), None);
    let said = costs(&bus);
    assert_eq!(said.len(), 1);
    assert_eq!(said[0].body["cost"], tokens(240_000, 12_800));
}

/// hgl-ai#4778: earlier figures of one task that do not fit the event kept the service from
/// its start, where no message is there to skip.
#[tokio::test]
async fn figures_that_cannot_be_stated_do_not_stop_the_start() {
    let (bus, hub, _, _) = fixture();
    let bad = json!({"workers": {"Not A Role": {"1": {
        "bound": {"host": "host-a", "account": "claude-a", "model": "m"},
        "runs": {"r0": [1, 1]},
    }}}});
    hub.doc_create(RECORD, bad).await.unwrap();
    publish(&bus, "t1", run("v3-topic")).await;
    let running = hgl_ai_usage::start(Arc::new(hub.clone())).await.unwrap();
    running.stop().await.unwrap();
    assert!(costs(&bus).is_empty());
    let done = hub.doc_get("doc.usage.task-history").await.unwrap();
    assert!(done.is_some());
}
