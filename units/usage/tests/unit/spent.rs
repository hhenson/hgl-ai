//! Quota refusals (`evt.usage.spent.v1`) published from `evt.bridge.turn` v2 and v3
//! (hgl-ai#5370, slice of hgl-ai#2398), with the contracts' examples as input.

use std::sync::Arc;

use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::{Ctx, Draft, Handled, Hub, Message, Unit};
use hgl_ai_usage::spent::{self, QuotaRefusal};
use hgl_ai_usage::{UsageService, schema, store};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::tasks::inputs;

struct Bench {
    bus: MemoryHub,
    ctx: Ctx,
    svc: UsageService,
}

fn bench() -> Bench {
    let (bus, _) = MemoryHub::scripted();
    bus.unit("bridge", "bridge", true);
    let ctx = Ctx {
        unit: "usage".into(),
        hub: Arc::new(bus.connect("usage")),
    };
    Bench {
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
/// account fingerprint and optional profile from standing account/binding records or directly.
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

    // 3) Direct 12-hex fingerprint on the turn (no standing account doc needed).
    let mut direct_turn = spent_worker_turn(Some("0a1b2c3d4e5f"));
    direct_turn["id"] = json!("20261219T124000Z-host-a-impl-demo-16-1-2");
    direct_turn["ended_at"] = json!("20261219T124100Z");
    b.turn(3, "turn-v3-direct", direct_turn).await;

    let events = b.spent_events();
    assert_eq!(events.len(), 3);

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

    assert_eq!(
        events[2].body,
        json!({
            "kind": "quota_refusal",
            "runtime": "claude",
            "account": "0a1b2c3d4e5f",
            "host": "host-a",
            "seat": "impl-16",
            "family": "claude",
            "model": "claude-opus-5-5",
            "at": "20261219T124100Z",
        })
    );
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

/// Replaced and forgotten account records are ignored when resolving a login.
#[tokio::test]
async fn replaced_and_forgotten_records_are_not_resolved() {
    let b = bench();

    // First account under `claude-a`, later replaced by a second account under the same login.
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

    // Register `claude-a` on `host-b` only, so `host-a` turns cannot resolve it.
    let other_host = account_reading("host-b", "claude-a", "5e1f0c2a9b77", None);
    b.account("acct-other", "host-b", other_host).await;

    let mut no_runtime = spent_worker_turn(Some("0a1b2c3d4e5f"));
    no_runtime.as_object_mut().unwrap().remove("runtime");

    let mut null_family = spent_worker_turn(Some("0a1b2c3d4e5f"));
    null_family["family"] = Value::Null;

    let mut no_model = spent_worker_turn(Some("0a1b2c3d4e5f"));
    no_model.as_object_mut().unwrap().remove("model");

    let no_account = spent_worker_turn(None);
    let unknown_login = spent_worker_turn(Some("claude-unknown"));
    let wrong_host_login = spent_worker_turn(Some("claude-a"));

    let mut bad_host = spent_worker_turn(Some("0a1b2c3d4e5f"));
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
