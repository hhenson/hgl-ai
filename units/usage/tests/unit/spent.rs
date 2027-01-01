//! Quota refusals (`evt.usage.spent.v1`) published from `evt.bridge.turn` v2 and v3
//! (hgl-ai#5370, slice of hgl-ai#2398), with the contracts' examples as input.

use std::collections::BTreeSet;
use std::sync::Arc;

use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::{Ctx, Draft, Handled, Hub, Message, Unit};
use hgl_ai_usage::spent::{self, QuotaRefusal};
use hgl_ai_usage::{UsageService, schema, store};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::tasks::inputs;

struct Bench {
    clock: hgl_ai_kit::ScriptedClock,
    bus: MemoryHub,
    ctx: Ctx,
    svc: UsageService,
}

fn bench() -> Bench {
    let (bus, clock) = MemoryHub::scripted();
    bus.unit("bridge", "bridge", true);
    let ctx = Ctx {
        unit: "usage".into(),
        hub: Arc::new(bus.connect("usage")),
    };
    Bench {
        clock,
        bus,
        ctx,
        svc: UsageService::default(),
    }
}

impl Bench {
    async fn publish(&self, kind: &str, v: u32, id: &str, host: &str, body: Value) -> Message {
        let bridge = self.bus.connect(&format!("bridge.{host}"));
        let draft = Draft::new(kind, body).v(v).id(id);
        bridge.publish(draft).await.unwrap();
        bridge.fetch(id).await.unwrap().unwrap()
    }

    async fn give(&self, kind: &str, v: u32, id: &str, host: &str, body: Value) -> Message {
        let msg = self.publish(kind, v, id, host, body).await;
        assert_eq!(
            self.svc.handle(&self.ctx, &msg).await,
            Handled::Done,
            "{id}"
        );
        msg
    }

    async fn account(&self, id: &str, host: &str, body: Value) {
        self.give("evt.bridge.account", 1, id, host, body).await;
    }

    async fn bound(&self, id: &str, host: &str, body: Value) {
        self.give("evt.bridge.seat", 1, id, host, body).await;
    }

    async fn turn(&self, v: u32, id: &str, body: Value) {
        self.give("evt.bridge.turn", v, id, "host-a", body).await;
    }

    fn spent_events(&self) -> Vec<Message> {
        let events: Vec<_> = self
            .bus
            .stored()
            .into_iter()
            .filter(|s| s.subject == "evt.usage.spent")
            .map(|s| s.decode().unwrap())
            .collect();
        for event in &events {
            assert_eq!(event.env.v, 1);
            assert!(schema::accepts("evt.usage.spent.v1", &event.body));
            let refusal: QuotaRefusal = serde_json::from_value(event.body.clone()).unwrap();
            refusal.validate().unwrap();
        }
        events
    }
}

fn example(path: &str) -> Value {
    let whole: Value = serde_json::from_str(&inputs::CONTRACTS[path]).unwrap();
    whole["body"].clone()
}

fn spent_worker_turn(account: Option<&str>) -> Value {
    let mut body = example("bridge/evt.bridge.turn.v2.examples/ok/failed.json");
    body["outcome"] = json!("quota");
    body["ending"] = json!({"kind": "allowance-spent"});
    if let Some(account) = account {
        body["account"] = json!(account);
    }
    body
}

fn account_reading(host: &str, login: &str, fp: &str, profile: Option<&str>) -> Value {
    let mut body = example("bridge/evt.bridge.account.v1.examples/ok/spent.json");
    body["host"] = json!(host);
    body["login"] = json!(login);
    body["account"] = json!(fp);
    if let Some(profile) = profile {
        body["profile"] = json!(profile);
    }
    body
}

#[test]
fn event_id_matches_v2_for_refusal() {
    let id = spent::event_id("turn-a", "20261205T041100Z");
    let digest = format!("{:x}", Sha256::digest("turn-a\x0020261205T041100Z"));
    assert_eq!(id, format!("allowance-spent-{}", &digest[..24]));
    assert_eq!(id.len(), 40);
    assert_eq!(id, spent::event_id("turn-a", "20261205T041100Z"));
    assert_ne!(id, spent::event_id("turn-b", "20261205T041100Z"));
    assert_ne!(id, spent::event_id("turn-a", "20261205T041101Z"));
}

/// v2 and v3 allowance-spent turns publish `evt.usage.spent.v1`, resolving the 12-hex
/// account fingerprint and optional profile from standing account records.
#[tokio::test]
async fn v2_and_v3_allowance_spent_turns_publish_quota_refusal() {
    let b = bench();

    // Standing account record for login `claude-a` with a profile.
    let reading = account_reading("host-a", "claude-a", "5e1f0c2a9b77", Some("anthropic"));
    b.account("acct-1", "host-a", reading).await;

    // 1) v2 failed turn with ending `allowance-spent` and login on the turn.
    let worker_turn = spent_worker_turn(Some("claude-a"));
    b.turn(2, "turn-v2-worker", worker_turn).await;

    // 2) v3 ended turn with outcome `quota` (bridge's own shape) on a control seat.
    let mut deputy_turn = example("bridge/evt.bridge.turn.v2.examples/ok/ended-deputy.json");
    deputy_turn["outcome"] = json!("quota");
    deputy_turn["account"] = json!("claude-a");
    b.turn(3, "turn-v3-deputy", deputy_turn).await;
    // Control seat counting still runs alongside spent publication.
    let hub = &b.ctx.hub;
    let doc = hub
        .doc_get("doc.usage.seat.control.deputy")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(doc.value["turns"], 1);
    assert_eq!(doc.value["outcomes"]["quota"], 1);

    let events = b.spent_events();
    assert_eq!(events.len(), 2);

    let first_id = spent::event_id(
        "20261219T120000Z-host-a-impl-demo-16-1-1",
        "20261219T123700Z",
    );
    assert_eq!(events[0].env.id, first_id);
    assert_eq!(
        events[0].body,
        json!({
            "kind": "quota_refusal",
            "runtime": "claude",
            "profile": "anthropic",
            "account": "5e1f0c2a9b77",
            "host": "host-a",
            "seat": "impl-16",
            "family": "claude",
            "model": "claude-opus-5-5",
            "at": "20261219T123700Z",
        })
    );
    let about = events[0].env.about.as_ref().unwrap();
    assert_eq!(about.repo.as_deref(), Some("demo"));
    assert_eq!(about.issue, Some(16));

    let second_id = spent::event_id("20261223T160000Z-host-a-deputy-1-1", "20261223T160100Z");
    assert_eq!(events[1].env.id, second_id);
    assert_eq!(
        events[1].body,
        json!({
            "kind": "quota_refusal",
            "runtime": "claude",
            "profile": "anthropic",
            "account": "5e1f0c2a9b77",
            "host": "host-a",
            "seat": "deputy",
            "family": "claude",
            "model": "model-b",
            "at": "20261223T160100Z",
        })
    );
    assert!(events[1].env.about.is_none());
}

/// A login whose name happens to be 12 lowercase hex digits is never emitted as a vendor
/// fingerprint without a standing account record mapping that login.
#[tokio::test]
async fn hex_looking_login_without_standing_record_is_skipped() {
    let b = bench();

    // Unseen 12-hex login must skip publication.
    let unseen = spent_worker_turn(Some("deadbeef1234"));
    b.turn(2, "turn-unseen-hex", unseen).await;
    assert!(b.spent_events().is_empty());

    // Login `0a1b2c3d4e5f` maps to vendor fingerprint `5e1f0c2a9b77`.
    let reading = account_reading("host-a", "0a1b2c3d4e5f", "5e1f0c2a9b77", None);
    b.account("acct-hex-login", "host-a", reading).await;

    let mut mapped = spent_worker_turn(Some("0a1b2c3d4e5f"));
    mapped["id"] = json!("20261219T121000Z-host-a-impl-demo-16-1-2");
    b.turn(2, "turn-mapped-hex", mapped).await;
    let events = b.spent_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].body["account"], "5e1f0c2a9b77");

    // After forgetting the standing record, the next turn skips rather than emitting the login.
    store::forget_account(b.ctx.hub.as_ref(), "5e1f0c2a9b77")
        .await
        .unwrap();
    let mut after_forget = spent_worker_turn(Some("0a1b2c3d4e5f"));
    after_forget["id"] = json!("20261219T125000Z-host-a-impl-demo-16-1-3");
    after_forget["ended_at"] = json!("20261219T125500Z");
    b.turn(2, "turn-after-forget", after_forget).await;
    assert_eq!(b.spent_events().len(), 1);
}

/// When the turn omits `account` or `model`, usage resolves them from the worker's standing
/// binding in `doc.usage.task.*` and then resolves the login to its 12-hex fingerprint.
#[tokio::test]
async fn standing_binding_supplies_account_and_model() {
    let b = bench();

    let reading = account_reading("host-a", "claude-a", "5e1f0c2a9b77", None);
    b.account("acct-1", "host-a", reading).await;

    let mut bound = example("bridge/evt.bridge.seat.v1.examples/ok/bound.json");
    bound["host"] = json!("host-a");
    bound["seat"] = json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": 16});
    bound["task"] = json!({"repo": "demo", "issue": 16});
    bound["account"] = json!("claude-a");
    bound["model"] = json!("claude-opus-5-5");
    bound["binding"] = json!({
        "number": 1,
        "host": "host-a",
        "account": "claude-a",
        "model": "claude-opus-5-5",
        "level": "full",
    });
    b.bound("bound-1", "host-a", bound).await;

    // Turn omits both `account` and `model`; standing binding + account record supply them.
    let mut turn = spent_worker_turn(None);
    turn.as_object_mut().unwrap().remove("model");
    b.turn(2, "turn-from-binding", turn).await;

    let events = b.spent_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].body["account"], "5e1f0c2a9b77");
    assert_eq!(events[0].body["model"], "claude-opus-5-5");
    assert!(events[0].body.get("profile").is_none());
}

/// Replaced and forgotten account records are ignored when resolving a login, and a clean
/// switch before the turn's start resolves to the replacement account.
#[tokio::test]
async fn replaced_and_forgotten_records_are_not_resolved() {
    let b = bench();

    // First account under `claude-a`, replaced before the turn started by a second account.
    let first = account_reading("host-a", "claude-a", "111111111111", None);
    b.account("acct-old", "host-a", first).await;
    let second = account_reading("host-a", "claude-a", "222222222222", None);
    b.account("acct-new", "host-a", second).await;

    let turn = spent_worker_turn(Some("claude-a"));
    b.turn(2, "turn-1", turn).await;
    let events = b.spent_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].body["account"], "222222222222");

    // Once the active account is forgotten, another turn for that login skips publication.
    store::forget_account(b.ctx.hub.as_ref(), "222222222222")
        .await
        .unwrap();
    let mut later = spent_worker_turn(Some("claude-a"));
    later["id"] = json!("20261219T130000Z-host-a-impl-demo-16-1-2");
    later["ended_at"] = json!("20261219T130500Z");
    b.turn(2, "turn-2", later).await;
    assert_eq!(b.spent_events().len(), 1);
}

/// When an account switch occurs during the turn or after the turn before delayed delivery,
/// standing account documents are ambiguous and publication is skipped rather than
/// misattributing the refusal to the newer account.
#[tokio::test]
async fn ambiguous_account_switch_during_or_after_turn_is_skipped() {
    // 1) Switch AFTER turn before delayed delivery: A at place 1, turn at place 2, B at place 3.
    let b = bench();
    let a = account_reading("host-a", "claude-a", "111111111111", None);
    b.account("acct-a", "host-a", a).await;
    let delayed_turn = b
        .publish(
            "evt.bridge.turn",
            2,
            "turn-delayed",
            "host-a",
            spent_worker_turn(Some("claude-a")),
        )
        .await;
    let mut acct_b = account_reading("host-a", "claude-a", "222222222222", None);
    acct_b["observed_at"] = json!("20261219T124000Z");
    acct_b["collected_at"] = json!("20261219T124004Z");
    b.account("acct-b", "host-a", acct_b).await;
    assert_eq!(
        b.svc.handle(&b.ctx, &delayed_turn).await,
        Handled::Done,
        "delayed turn after switch"
    );
    assert!(b.spent_events().is_empty());

    // 2) Switch DURING turn: A before start (11:50), turn runs 12:00..12:37, B reported at 12:10.
    let b = bench();
    let mut acct_a = account_reading("host-a", "claude-a", "111111111111", None);
    acct_a["observed_at"] = json!("20261219T115000Z");
    acct_a["collected_at"] = json!("20261219T115004Z");
    b.account("acct-a", "host-a", acct_a).await;
    let mut acct_b = account_reading("host-a", "claude-a", "222222222222", None);
    acct_b["observed_at"] = json!("20261219T121000Z");
    acct_b["collected_at"] = json!("20261219T121004Z");
    b.account("acct-b", "host-a", acct_b).await;
    let turn = spent_worker_turn(Some("claude-a"));
    b.turn(2, "turn-mid-switch", turn).await;
    assert!(b.spent_events().is_empty());

    // 3) Same-second switch at `started_at` (12:00:00): second precision cannot order them.
    let b = bench();
    let mut acct_a = account_reading("host-a", "claude-a", "111111111111", None);
    acct_a["observed_at"] = json!("20261219T115000Z");
    acct_a["collected_at"] = json!("20261219T115004Z");
    b.account("acct-a", "host-a", acct_a).await;
    let mut acct_b = account_reading("host-a", "claude-a", "222222222222", None);
    acct_b["observed_at"] = json!("20261219T120000Z");
    acct_b["collected_at"] = json!("20261219T120000Z");
    b.account("acct-b", "host-a", acct_b).await;
    let turn = spent_worker_turn(Some("claude-a"));
    b.turn(2, "turn-same-second-switch", turn).await;
    assert!(b.spent_events().is_empty());

    // 4) Another login overwrites shared account A's host/login, then `claude-a` switches to
    // B mid-turn at 12:10 so only B matches `(host-a, claude-a)`: still skipped.
    let b = bench();
    let mut acct_a = account_reading("host-a", "claude-a", "111111111111", None);
    acct_a["observed_at"] = json!("20261219T115000Z");
    acct_a["collected_at"] = json!("20261219T115004Z");
    b.account("acct-a", "host-a", acct_a).await;
    let mut shared_a = account_reading("host-b", "claude-other", "111111111111", None);
    shared_a["observed_at"] = json!("20261219T115500Z");
    shared_a["collected_at"] = json!("20261219T115504Z");
    b.account("acct-a-shared", "host-b", shared_a).await;
    let mut acct_b = account_reading("host-a", "claude-a", "222222222222", None);
    acct_b["observed_at"] = json!("20261219T121000Z");
    acct_b["collected_at"] = json!("20261219T121004Z");
    b.account("acct-b", "host-a", acct_b).await;
    let turn = spent_worker_turn(Some("claude-a"));
    b.turn(2, "turn-shared-overwrite-switch", turn).await;
    assert!(b.spent_events().is_empty());

    // 5) Sole standing record first folded AFTER the turn's EVT place is also skipped.
    let b = bench();
    let early_turn = b
        .publish(
            "evt.bridge.turn",
            2,
            "turn-before-acct",
            "host-a",
            spent_worker_turn(Some("claude-a")),
        )
        .await;
    let late_acct = account_reading("host-a", "claude-a", "5e1f0c2a9b77", None);
    b.account("acct-late", "host-a", late_acct).await;
    assert_eq!(b.svc.handle(&b.ctx, &early_turn).await, Handled::Done);
    assert!(b.spent_events().is_empty());
}

/// Long review roles (32+ chars) and long topic names use bounded hashed tokens that fit
/// `evt.usage.spent.v1` and keep distinct workers, topics, and control seats apart.
#[tokio::test]
async fn long_worker_roles_and_topics_keep_distinct_bounded_seats() {
    let b = bench();
    let reading = account_reading("host-a", "claude-a", "5e1f0c2a9b77", None);
    b.account("acct-1", "host-a", reading).await;

    let role_32 = format!("review-{}", "a".repeat(25));
    let role_38_a = format!("review-{}a", "b".repeat(30));
    let role_38_b = format!("review-{}b", "b".repeat(30));
    let topic_30 = "t".repeat(30);

    let seats = [
        json!({"kind": "worker", "role": role_32, "repo": "demo", "issue": 1}),
        json!({"kind": "worker", "role": role_32, "repo": "demo", "issue": 2}),
        json!({"kind": "worker", "role": role_38_a, "repo": "demo", "issue": 1}),
        json!({"kind": "worker", "role": role_38_b, "repo": "demo", "issue": 1}),
        json!({"kind": "topic", "name": topic_30, "repo": "demo", "issue": 100}),
        json!({"kind": "topic", "name": topic_30, "repo": "demo", "issue": 200}),
        json!({"kind": "control", "name": topic_30}),
    ];
    for (n, seat) in seats.into_iter().enumerate() {
        let mut body = spent_worker_turn(Some("claude-a"));
        body["id"] = json!(format!("20261219T120000Z-host-a-seat-1-{}", n + 1));
        if let Some(issue) = seat.get("issue") {
            body["task"] = json!({"repo": seat["repo"], "issue": issue});
            body["target"]["repo"] = seat["repo"].clone();
            body["target"]["issue"] = issue.clone();
        } else {
            let fields = body.as_object_mut().unwrap();
            for field in ["task", "binding", "start_head", "end_head", "forge_has"] {
                fields.remove(field);
            }
            body["target"] = json!({"kind": "inbox"});
            body["can_write"] = json!(false);
        }
        body["seat"] = seat;
        b.turn(2, &format!("turn-long-{n}"), body).await;
    }

    let events = b.spent_events();
    assert_eq!(events.len(), 7);
    let unique: BTreeSet<&str> = events
        .iter()
        .map(|e| e.body["seat"].as_str().unwrap())
        .collect();
    assert_eq!(unique.len(), 7);
    assert!(unique.contains(topic_30.as_str()));
}

#[tokio::test]
async fn non_spent_turn_endings_publish_nothing() {
    let b = bench();

    let reading = account_reading("host-a", "claude-a", "5e1f0c2a9b77", None);
    b.account("acct-1", "host-a", reading).await;

    let v2 = "bridge/evt.bridge.turn.v2.examples/ok";
    for name in [
        "started",
        "ended",
        "ended-deputy",
        "displaced",
        "failed",
        "failed-restart",
        "round-end-done",
    ] {
        let mut body = example(&format!("{v2}/{name}.json"));
        if body.get("account").is_some() {
            body["account"] = json!("claude-a");
        }
        b.turn(2, name, body).await;
    }

    let mut refused = example("bridge/evt.bridge.turn.v3.examples/ok/failed-refused-review.json");
    refused["account"] = json!("claude-a");
    b.turn(3, "v3-refused", refused).await;

    assert!(b.spent_events().is_empty());
}

#[tokio::test]
async fn missing_or_unresolvable_fields_skip_without_error() {
    let b = bench();

    // Register `claude-a` on `host-a`, and `claude-b` on `host-b` only.
    let own_host = account_reading("host-a", "claude-a", "5e1f0c2a9b77", None);
    b.account("acct-own", "host-a", own_host).await;
    let other_host = account_reading("host-b", "claude-b", "0a1b2c3d4e5f", None);
    b.account("acct-other", "host-b", other_host).await;

    let mut no_runtime = spent_worker_turn(Some("claude-a"));
    no_runtime.as_object_mut().unwrap().remove("runtime");

    let mut null_family = spent_worker_turn(Some("claude-a"));
    null_family["family"] = Value::Null;

    let mut no_model = spent_worker_turn(Some("claude-a"));
    no_model.as_object_mut().unwrap().remove("model");

    let no_account = spent_worker_turn(None);
    let unknown_login = spent_worker_turn(Some("claude-unknown"));
    let wrong_host_login = spent_worker_turn(Some("claude-b"));

    let mut bad_host = spent_worker_turn(Some("claude-a"));
    bad_host["host"] = json!("host.with.dot");

    for (n, (label, mut body)) in [
        ("no-runtime", no_runtime),
        ("null-family", null_family),
        ("no-model", no_model),
        ("no-account", no_account),
        ("unknown-login", unknown_login),
        ("wrong-host-login", wrong_host_login),
        ("bad-host", bad_host),
    ]
    .into_iter()
    .enumerate()
    {
        body["id"] = json!(format!("20261219T120000Z-host-a-impl-demo-16-1-{}", n + 1));
        b.turn(2, label, body).await;
    }

    assert!(b.spent_events().is_empty());
}

#[tokio::test]
async fn replay_and_restart_never_emit_duplicate_spent_events() {
    let b = bench();

    let reading = account_reading("host-a", "claude-a", "5e1f0c2a9b77", None);
    b.account("acct-1", "host-a", reading).await;

    // Hub cut on publish returns Stuck; retry on a restarted service publishes once.
    b.bus.cut("evt.usage.spent", 0);
    let turn = spent_worker_turn(Some("claude-a"));
    let mut msg = b
        .publish("evt.bridge.turn", 2, "turn-1", "host-a", turn.clone())
        .await;
    let handled = b.svc.handle(&b.ctx, &msg).await;
    assert!(matches!(handled, Handled::Stuck(_)), "{handled:?}");
    assert!(b.spent_events().is_empty());

    let restarted = UsageService::default();
    assert_eq!(restarted.handle(&b.ctx, &msg).await, Handled::Done);
    assert_eq!(b.spent_events().len(), 1);

    // Exact redelivery, shifted place, and replay with a new source event id emit nothing more.
    assert_eq!(restarted.handle(&b.ctx, &msg).await, Handled::Done);
    msg.place.seq += 100;
    assert_eq!(restarted.handle(&b.ctx, &msg).await, Handled::Done);
    let replay = b
        .publish("evt.bridge.turn", 2, "turn-1-replayed", "host-a", turn)
        .await;
    assert_eq!(restarted.handle(&b.ctx, &replay).await, Handled::Done);

    assert_eq!(b.spent_events().len(), 1);
}

async fn refusal(b: Bench) -> (Bench, Message) {
    b.account(
        "acct-1",
        "host-a",
        account_reading("host-a", "claude-a", "5e1f0c2a9b77", None),
    )
    .await;
    let msg = b
        .publish(
            "evt.bridge.turn",
            2,
            "turn-1",
            "host-a",
            spent_worker_turn(Some("claude-a")),
        )
        .await;
    (b, msg)
}

#[tokio::test]
async fn a_new_refusal_and_its_replay_need_no_stream_wide_id_lookup() {
    let (b, msg) = refusal(bench()).await;
    let hub = super::fail_read(&b.ctx, "fetch");
    assert!(spent::publish_if_spent(hub.as_ref(), &msg).await.unwrap());
    assert!(!spent::publish_if_spent(hub.as_ref(), &msg).await.unwrap());
    let hub = super::fail_read(&b.ctx, ACCOUNT_KEY);
    assert!(!spent::publish_if_spent(hub.as_ref(), &msg).await.unwrap());
    assert!(hub.fail_get.lock().unwrap().is_some());
    assert_eq!(b.spent_events().len(), 1);
}

#[tokio::test]
async fn an_uncertain_spent_send_survives_the_window_but_not_stream_replacement() {
    let (b, msg) = refusal(bench()).await;
    let hub = b.ctx.hub.as_ref();
    let id = spent::event_id(
        msg.body["id"].as_str().unwrap(),
        msg.body["ended_at"].as_str().unwrap(),
    );
    let key = format!("doc.usage.spent-receipt.{id}");
    // The event is stored but the receipt update fails.
    b.bus.cut(&key, 1);
    assert!(spent::publish_if_spent(hub, &msg).await.is_err());
    assert_eq!(b.spent_events().len(), 1);
    b.clock.advance(chrono::Duration::days(3));
    assert!(!spent::publish_if_spent(hub, &msg).await.unwrap());
    assert_eq!(b.spent_events().len(), 1);
    assert_eq!(
        hub.doc_get(&key).await.unwrap().unwrap().value["sent"],
        true
    );
    b.bus.remake_stream(hgl_ai_kit::hub::EVENTS);
    assert!(spent::publish_if_spent(hub, &msg).await.unwrap());
    assert_eq!(b.spent_events().len(), 1);
}

#[tokio::test]
async fn upgrade_imports_legacy_spent_before_and_after_the_initial_scan() {
    for late in [false, true] {
        let b = bench();
        if late {
            let running = hgl_ai_usage::start(b.ctx.hub.clone()).await.unwrap();
            running.stop().await.unwrap();
        }
        let (b, msg) = refusal(b).await;
        let hub = b.ctx.hub.as_ref();
        // Leave the event alone, as an instance without receipts would.
        assert!(spent::publish_if_spent(hub, &msg).await.unwrap());
        let key = format!("doc.usage.spent-receipt.{}", b.spent_events()[0].env.id);
        let receipt = hub.doc_get(&key).await.unwrap().unwrap();
        hub.doc_delete(&key, receipt.revision).await.unwrap();
        b.clock.advance(chrono::Duration::days(3));
        if !late {
            let running = hgl_ai_usage::start(b.ctx.hub.clone()).await.unwrap();
            running.stop().await.unwrap();
            assert!(hub.doc_get(&key).await.unwrap().is_some());
        }
        assert!(!spent::publish_if_spent(hub, &msg).await.unwrap());
        assert_eq!(b.spent_events().len(), 1);
    }
}

#[tokio::test]
async fn unrelated_events_at_publication_do_not_stall_spent() {
    contend(false).await;
}

#[tokio::test]
async fn a_delayed_retry_cannot_duplicate_a_competing_send() {
    contend(true).await;
}

async fn contend(competing_sender: bool) {
    let (b, msg) = refusal(bench()).await;
    let hub = b.ctx.hub.as_ref();
    let send = spent::publish_if_spent(hub, &msg);
    tokio::pin!(send);
    let first = b.bus.gate("publish:evt.usage.spent");
    let second = b.bus.gate("publish:evt.usage.spent");
    tokio::select! {
        () = first.reached() => {}
        _ = &mut send => panic!("missed first publication"),
    }
    hub.publish(Draft::new("evt.usage.cost", json!({})))
        .await
        .unwrap();
    first.open();
    tokio::select! {
        () = second.reached() => {}
        _ = &mut send => panic!("missed retry"),
    }
    if competing_sender {
        assert!(spent::publish_if_spent(hub, &msg).await.unwrap());
        b.clock.advance(chrono::Duration::days(3));
    } else {
        hub.publish(Draft::new("evt.usage.cost", json!({})))
            .await
            .unwrap();
    }
    second.open();
    assert_eq!(send.await.unwrap(), !competing_sender);
    assert_eq!(b.spent_events().len(), 1);
}

#[tokio::test]
async fn legacy_send_during_resolution_is_covered_even_after_a_cut() {
    let b = bench();
    hgl_ai_usage::start(b.ctx.hub.clone())
        .await
        .unwrap()
        .stop()
        .await
        .unwrap();
    let (b, msg) = refusal(b).await;
    let hub = b.ctx.hub.as_ref();
    let gate = b.bus.gate("get:doc.usage.account.claude.5e1f0c2a9b77");
    let send = spent::publish_if_spent(hub, &msg);
    tokio::pin!(send);
    tokio::select! {
        () = gate.reached() => {}
        _ = &mut send => panic!("missed account lookup"),
    }
    let id = spent::event_id(
        msg.body["id"].as_str().unwrap(),
        msg.body["ended_at"].as_str().unwrap(),
    );
    hub.publish(Draft::new(spent::SPENT, json!({})).id(&id))
        .await
        .unwrap();
    b.bus.cut(spent::SPENT, 0);
    gate.open();
    assert!(!send.await.unwrap());
    b.clock.advance(chrono::Duration::days(3));
    assert!(!spent::publish_if_spent(hub, &msg).await.unwrap());
    assert_eq!(
        b.bus
            .stored()
            .iter()
            .filter(|m| m.subject == spent::SPENT)
            .count(),
        1
    );
}

#[tokio::test]
async fn an_old_import_cannot_replace_a_new_streams_receipt() {
    let (b, msg) = refusal(bench()).await;
    let hub = b.ctx.hub.as_ref();
    assert!(spent::publish_if_spent(hub, &msg).await.unwrap());
    let key = format!("doc.usage.spent-receipt.{}", b.spent_events()[0].env.id);
    let receipt = hub.doc_get(&key).await.unwrap().unwrap();
    hub.doc_delete(&key, receipt.revision).await.unwrap();
    let fault = super::fail_read(&b.ctx, "gate-spent-read");
    let gate = b.bus.gate("get:doc.usage.test-spent-read");
    let import = spent::publish_if_spent(fault.as_ref(), &msg);
    tokio::pin!(import);
    tokio::select! {
        () = gate.reached() => {}
        _ = &mut import => panic!("missed import"),
    }
    b.bus.remake_stream(hgl_ai_kit::hub::EVENTS);
    assert!(spent::publish_if_spent(hub, &msg).await.unwrap());
    let fresh = hub.doc_get(&key).await.unwrap().unwrap();
    gate.open();
    assert!(import.await.is_err());
    assert_eq!(hub.doc_get(&key).await.unwrap().unwrap(), fresh);
    b.clock.advance(chrono::Duration::days(3));
    assert!(!spent::publish_if_spent(hub, &msg).await.unwrap());
    assert_eq!(b.spent_events().len(), 1);
}

#[tokio::test]
async fn legacy_catch_up_runs_outside_the_reader_and_resumes_after_stop() {
    let b = bench();
    hgl_ai_usage::start(b.ctx.hub.clone())
        .await
        .unwrap()
        .stop()
        .await
        .unwrap();
    let fault = super::fail_read(&b.ctx, "gate-spent-read");
    let mut service = hgl_ai_usage::start(fault).await.unwrap();
    let gate = b.bus.gate("get:doc.usage.test-spent-read");
    b.ctx
        .hub
        .publish(Draft::new("evt.usage.cost", json!({})))
        .await
        .unwrap();
    let (b, _) = refusal(b).await;
    tokio::select! {
        () = gate.reached() => {}
        status = service.wait(|s|s.stuck.is_some()) => panic!("turn stuck: {:?}",status.stuck),
    }
    b.publish(
        "evt.bridge.account",
        1,
        "next-reading",
        "host-a",
        account_reading("host-a", "claude-a", "abcdef123456", None),
    )
    .await;
    let status = service
        .wait(|s| s.stuck.is_some() || s.handled.iter().any(|(_, id, _)| id == "next-reading"))
        .await;
    assert_eq!(status.stuck, None);
    assert!(b.spent_events().is_empty());
    service.stop().await.unwrap();
    let restarted = hgl_ai_usage::start(b.ctx.hub.clone()).await.unwrap();
    b.bus
        .until(|bus| bus.stored().iter().any(|m| m.subject == spent::SPENT))
        .await;
    gate.open();
    restarted.stop().await.unwrap();
    assert_eq!(b.spent_events().len(), 1);
    assert_eq!(b.spent_events()[0].body["account"], "5e1f0c2a9b77");
}

const ACCOUNT_KEY: &str = "doc.usage.account.claude.5e1f0c2a9b77";

#[tokio::test]
async fn saved_refusal_survives_redelivery_without_an_account_read() {
    let (b, msg) = refusal(bench()).await;
    let ack = b.bus.gate(&format!("ack:{}", msg.place));
    let send = b.bus.gate("publish:evt.usage.spent");
    let first = hgl_ai_usage::start(b.ctx.hub.clone()).await.unwrap();
    ack.reached().await;
    send.reached().await;
    assert!(first.stop_unless(std::future::ready(())).await.is_none());
    b.bus.redeliver(&msg.place);
    let paused = b.bus.gate("publish:evt.usage.spent");
    let fault = super::fail_read(&b.ctx, ACCOUNT_KEY);
    let mut next = hgl_ai_usage::start(fault.clone()).await.unwrap();
    paused.reached().await;
    let status = next
        .wait(|s| s.stuck.is_some() || s.handled.iter().any(|(_, id, _)| id == &msg.env.id))
        .await;
    assert_eq!(status.stuck, None);
    assert!(fault.fail_get.lock().unwrap().is_some());
    paused.open();
    b.bus
        .until(|bus| bus.stored().iter().any(|m| m.subject == spent::SPENT))
        .await;
    next.stop().await.unwrap();
    assert_eq!(b.spent_events().len(), 1);
}

async fn queue(b: &Bench, turn: &str) -> String {
    let id = spent::event_id(turn, "20261205T041100Z");
    let stream = b.ctx.hub.stream_state(spent::SPENT).await.unwrap().created;
    let body = example("usage/evt.usage.spent.v1.examples/ok/refused-turn.json");
    b.ctx
        .hub
        .doc_create(
            &format!("doc.usage.spent-pending.{id}"),
            json!({"stream":stream,"body":body}),
        )
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn a_contested_refusal_gives_other_ids_a_turn_between_retries() {
    let b = bench();
    let first = queue(&b, "first").await;
    let mut gate = b.bus.gate("publish:evt.usage.spent");
    let running = hgl_ai_usage::start(b.ctx.hub.clone()).await.unwrap();
    for turn in ["second", "third", "fourth"] {
        gate.reached().await;
        let other = queue(&b, turn).await;
        b.ctx
            .hub
            .publish(Draft::new("evt.usage.cost", json!({})))
            .await
            .unwrap();
        gate.open();
        b.bus
            .until(|_| {
                b.spent_events()
                    .iter()
                    .any(|m| m.env.id == other || m.env.id == first)
            })
            .await;
        assert_eq!(b.spent_events().last().unwrap().env.id, other);
        gate = b.bus.gate("publish:evt.usage.spent");
        b.clock.advance(chrono::Duration::minutes(1));
    }
    gate.reached().await;
    gate.open();
    b.bus
        .until(|_| b.spent_events().iter().any(|m| m.env.id == first))
        .await;
    running.stop().await.unwrap();
    assert_eq!(b.spent_events().len(), 4);
}

#[tokio::test]
async fn a_slow_failure_does_not_restart_the_watch_before_the_third_refusal() {
    let b = bench();
    let hub = b.ctx.hub.as_ref();
    for name in ["first", "second"] {
        hub.doc_create(&format!("doc.usage.spent-pending.{name}"), json!({}))
            .await
            .unwrap();
    }
    let healthy = queue(&b, "third").await;
    let slow = b.bus.gate("get:doc.usage.spent-pending.second");
    let again = b.bus.gate("get:doc.usage.spent-pending.second");
    let running = hgl_ai_usage::start(b.ctx.hub.clone()).await.unwrap();
    slow.reached().await;
    b.clock.advance(chrono::Duration::minutes(1));
    slow.open();
    tokio::select! {
        ()=again.reached()=>panic!("second failure retried before the unread suffix"),
        ()=b.bus.until(|_|!b.spent_events().is_empty())=>{}
    }
    assert_eq!(b.spent_events()[0].env.id, healthy);
    running.stop().await.unwrap();
}
