use std::sync::Arc;

use hgl_ai_kit::clock::{ScriptedClock, parse_stamp};
use hgl_ai_kit::hub::Message;
use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_kit::{Clock, Draft, Handled, Running, command::WithValue};
use serde_json::Value;

use super::*;
use crate::{command, ledger, rules::RULES_KEY, service};

const START: &str = "20270101T080000Z";
const REPORT: &str = "doc.deploy.host.host-a";

/// A service on a hub in memory. Nothing but its ticks moves the clock.
struct Farm {
    mem: MemoryHub,
    clock: ScriptedClock,
    running: Running,
    ticks: u64,
}

fn report(units: &[&str]) -> Value {
    let row = json!({
        "installed": "a".repeat(40), "last_round": START, "state": "idle",
        "failed": {}, "seconds": {}, "since_us": 0
    });
    let units: BTreeMap<&str, Value> = units.iter().map(|u| (*u, row.clone())).collect();
    json!({ "running_version": "1", "updated_at": START, "units": units })
}

async fn start(mem: &MemoryHub) -> Running {
    service::start(Arc::new(mem.connect("watcher")))
        .await
        .unwrap()
}

impl Farm {
    async fn new(stall_limits: Value, units: &[&str]) -> Self {
        let (mem, clock) = MemoryHub::scripted();
        clock.set(parse_stamp(START).unwrap());
        mem.connect("rules")
            .doc_create(RULES_KEY, json!({ "stall_limits": stall_limits }))
            .await
            .unwrap();
        mem.connect("deploy")
            .doc_create(REPORT, report(units))
            .await
            .unwrap();
        // A bucket of some bytes has a key.
        mem.connect("forge")
            .doc_create("doc.forge.first", json!({}))
            .await
            .unwrap();
        let running = start(&mem).await;
        Self {
            mem,
            clock,
            running,
            ticks: 0,
        }
    }

    async fn send_tick(&mut self) -> String {
        self.ticks += 1;
        let now = self.clock.now();
        let body = json!({
            "schedule": "watch", "seq": self.ticks, "due": utc_stamp(now),
            "not_after": utc_stamp(now + TimeDelta::minutes(5)),
        });
        let id = format!("tick-{}", self.ticks);
        let tick = Draft::new(service::TICK_KIND, body).id(&id);
        let scheduler = self.mem.connect("scheduler");
        scheduler.publish(tick).await.unwrap();
        id
    }

    async fn handled(&mut self, id: &str) {
        let seen = self
            .running
            .wait(|s| s.stuck.is_some() || s.handled.iter().any(|(_, done, _)| done == id))
            .await;
        assert_eq!(seen.stuck, None);
        let (.., how) = seen.handled.iter().find(|(_, done, _)| done == id).unwrap();
        assert_eq!(*how, Handled::Done);
    }

    /// Send one tick and wait until it is handled.
    async fn round(&mut self) {
        let id = self.send_tick().await;
        self.handled(&id).await;
    }

    /// One tick at each hour, the first now.
    async fn hours(&mut self, n: usize) {
        for _ in 0..n {
            self.round().await;
            self.clock.advance(TimeDelta::hours(1));
        }
    }

    fn stalls(&self) -> Vec<Message> {
        let stored = self.mem.stored();
        let stalls = stored.iter().filter(|m| m.subject == "evt.watcher.stall");
        stalls.map(|m| m.decode().unwrap()).collect()
    }

    fn cleared(&self) -> Vec<Message> {
        let stored = self.mem.stored();
        let cleared = stored.iter().filter(|m| m.subject == "evt.watcher.cleared");
        cleared.map(|m| m.decode().unwrap()).collect()
    }

    async fn active(&self) -> Vec<String> {
        let hub = self.mem.connect("watcher");
        let (ledger, _) = ledger::load(&hub).await.unwrap();
        ledger.active.into_keys().collect()
    }

    async fn check(&self) -> WithValue {
        let hub = self.mem.connect("watcher");
        let failed = command::run_check(&hub).await.unwrap_err();
        failed.downcast().unwrap()
    }
}

#[tokio::test]
async fn a_bucket_over_its_limit_is_reported_once_a_day_until_a_read_finds_it_under() {
    let mut farm = Farm::new(json!({}), &["forge"]).await;
    let forge = "bucket-size:forge:bucket_gb";
    farm.mem.weigh("KV_doc_forge", 10 * GB);
    farm.hours(1).await;
    assert!(farm.stalls().is_empty(), "at the limit is not past it");

    let first = utc_stamp(farm.clock.now());
    farm.mem.weigh("KV_doc_forge", 10 * GB + 1);
    farm.hours(30).await;
    // No answer, at a time when it is under: nothing is known, so nothing is cleared.
    farm.mem.weigh("KV_doc_forge", GB);
    farm.mem.cut("stream:KV_doc_forge", 0);
    farm.hours(1).await;
    assert_eq!(farm.active().await, [forge]);
    farm.mem.weigh("KV_doc_forge", 11 * GB);
    farm.hours(41).await;

    let stalls = farm.stalls();
    assert_eq!(stalls.len(), 3, "three days");
    for stall in &stalls {
        assert_eq!(stall.env.v, 10);
        assert!(schema::accepts("evt.watcher.stall.v10", &stall.body));
        assert_eq!(stall.body["key"], forge);
        assert_eq!(stall.body["since"], first);
        assert_eq!(stall.body["unit"], "forge");
        let limit = json!({ "name": "bucket_gb", "gb": 10 });
        assert_eq!(stall.body["limit"], limit);
    }
    assert_eq!(stalls[0].body["bytes"], 10 * GB + 1);
    assert_eq!(stalls[2].body["bytes"], 11 * GB);
    assert!(farm.cleared().is_empty());

    farm.mem.weigh("KV_doc_forge", 10 * GB);
    farm.hours(1).await;
    assert!(farm.active().await.is_empty());
    assert_eq!(farm.stalls().len(), 3);
    let cleared = farm.cleared();
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0].env.v, 1);
    assert!(schema::accepts("evt.watcher.cleared.v1", &cleared[0].body));
    assert_eq!(cleared[0].body["key"], forge);
    assert_eq!(cleared[0].body["event"], stalls[2].env.id);

    let again = utc_stamp(farm.clock.now());
    farm.mem.weigh("KV_doc_forge", 12 * GB);
    farm.hours(1).await;
    assert_eq!(farm.stalls()[3].body["since"], again);
    farm.running.stop().await.unwrap();
}

/// Also for a unit that no report names any more: its incident is its own.
#[tokio::test]
async fn a_report_that_is_gone_ends_no_incident() {
    let mut farm = Farm::new(json!({}), &["forge"]).await;
    farm.mem.weigh("KV_doc_forge", 11 * GB);
    farm.hours(1).await;
    assert_eq!(farm.active().await.len(), 1);
    let deploy = farm.mem.connect("deploy");
    let revision = deploy.doc_get(REPORT).await.unwrap().unwrap().revision;
    deploy.doc_delete(REPORT, revision).await.unwrap();
    farm.hours(1).await;
    assert_eq!(farm.active().await.len(), 1);
    farm.mem.weigh("KV_doc_forge", GB);
    farm.hours(1).await;
    assert!(farm.active().await.is_empty());
    farm.running.stop().await.unwrap();
}

#[tokio::test]
async fn a_day_of_ticks_and_a_restart_ask_for_each_bucket_24_times() {
    let mut farm = Farm::new(json!({}), &["forge", "state"]).await;
    let asked = ["forge", "state"];
    for unit in asked {
        // The 25th request fails.
        farm.mem.cut(&format!("stream:KV_doc_{unit}"), 24);
    }
    for n in 0..24 * 12 {
        if n == 150 {
            farm.running.stop().await.unwrap();
            farm.running = start(&farm.mem).await;
        }
        farm.round().await;
        farm.clock.advance(TimeDelta::minutes(5));
    }
    let hub = farm.mem.connect("watcher");
    for unit in asked {
        let of = format!("doc.{unit}.alive.>");
        assert!(hub.stream_state(&of).await.is_err(), "{unit}: fewer");
        assert!(hub.stream_state(&of).await.is_ok(), "{unit}: more");
    }
    farm.running.stop().await.unwrap();
}

#[tokio::test]
async fn a_limit_of_one_unit_is_its_alone_and_the_operator_reads_which_and_where() {
    let limits = json!({
        "bucket_keys": { "all": 4, "units": { "forge": 2.0 } },
        "bucket_alert_every": "2h",
    });
    let units = ["forge", "lander", "cli"];
    let mut farm = Farm::new(limits, &units).await;
    for unit in ["forge", "lander"] {
        let hub = farm.mem.connect(unit);
        for n in 0..3 {
            let name = format!("doc.{unit}.thing.{n}");
            let made = hub.doc_create(&name, json!({})).await.unwrap();
            if n == 0 {
                hub.doc_delete(&name, made).await.unwrap();
            }
        }
    }
    farm.hours(3).await;
    let stalls = farm.stalls();
    assert_eq!(stalls.len(), 2, "at once and after two hours");
    let body = &stalls[0].body;
    assert_eq!(body["unit"], "forge");
    // The deleted one counts beside the three that are there, and the watcher never asks for `cli`, which has no bucket.
    assert_eq!(body["keys"], 4);
    let limit = json!({ "name": "bucket_keys", "keys": 2 });
    assert_eq!(body["limit"], limit);

    let found = farm.check().await;
    assert_eq!(found.value[0]["since"], START);
    assert_eq!(
        found.text.lines().next().unwrap(),
        "the bucket of forge has 4 keys, more than its limit of 2, since 20270101T080000Z; \
         where to look: the sweep's count of its keys by family"
    );
    farm.running.stop().await.unwrap();
}

#[test]
fn the_defaults_are_those_of_the_contract() {
    let of = |rows: Value| Rules::from_value(&json!({ "stall_limits": rows })).unwrap();
    let limits = of(json!({})).stall_limits;
    assert_eq!(limits.bucket_keys("state"), 150_000);
    assert_eq!(
        (limits.bucket_gb("forge"), limits.bucket_gb("state")),
        (10, 40)
    );
    assert_eq!(limits.bucket_alert_every(), TimeDelta::days(1));
    let limits = of(json!({ "bucket_gb": { "all": 5 } })).stall_limits;
    assert_eq!(
        (limits.bucket_gb("forge"), limits.bucket_gb("state")),
        (5, 40)
    );
    let limits = of(json!({ "bucket_gb": { "units": { "state": 60 } } })).stall_limits;
    assert_eq!(
        (limits.bucket_gb("forge"), limits.bucket_gb("state")),
        (10, 60)
    );
}

/// A hub that does not answer for one bucket: the other checks have reported before it is
/// asked, the next bucket is read after the time limit, and health and `check` name the one.
#[tokio::test(start_paused = true)]
async fn a_bucket_without_an_answer_holds_up_no_other_check() {
    let mut farm = Farm::new(json!({}), &["forge", "state"]).await;
    farm.mem.weigh("KV_doc_state", 41 * GB);
    let host = json!({
        "host": "host-a", "updated_at": START, "free_measured": true,
        "work_root_free_gb": 1, "min_free_gb": 10,
        "folded": { "place": 1, "id": "h1" }, "trees": []
    });
    let state = farm.mem.connect("state");
    state
        .doc_create("doc.state.host.host-a", host)
        .await
        .unwrap();

    let gate = farm.mem.gate("stream:KV_doc_forge");
    let id = farm.send_tick().await;
    gate.reached().await;
    let kinds = |farm: &Farm| -> Vec<Value> {
        let stalls = farm.stalls().into_iter();
        stalls.map(|m| m.body["kind"].clone()).collect()
    };
    assert_eq!(kinds(&farm), ["disk"]);
    farm.handled(&id).await;
    assert_eq!(kinds(&farm), ["disk", "bucket_size"]);
    assert_eq!(
        farm.active().await,
        ["bucket-size:state:bucket_gb", "disk:host-a"]
    );

    let why = "KV_doc_forge: no answer in 2s";
    farm.mem.only("req.watcher.health", &["operator"]);
    let asked = Draft::new("req.watcher.health", json!({}));
    let until = farm.clock.now() + TimeDelta::minutes(1);
    let operator = farm.mem.connect("operator");
    let health = operator.request(asked, until).await.unwrap();
    let health = format!("{health:?}");
    assert!(
        health.contains("buckets") && health.contains(why),
        "{health}"
    );

    let _gate = farm.mem.gate("stream:KV_doc_forge");
    let found = farm.check().await;
    let missing = found.value["bucket_check_error"].as_str().unwrap();
    assert!(missing.contains(why), "{missing}");
    assert_eq!(found.value["stalls"].as_array().unwrap().len(), 2);
    farm.running.stop().await.unwrap();
}
