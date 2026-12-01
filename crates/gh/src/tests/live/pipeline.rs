//! The published pipeline (hgl-ai#599) over a real hub.

use serde_json::{Value, json};

use super::*;
use crate::Settings;
use crate::bot::{BotState, NoteState};
use crate::gate::{Kind, Outcome};
use crate::pipeline;
use crate::table::{Checks, PrInfo, Row};
use crate::train::{Car, MergeKind, Train};

const MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const PUSHED: &str = "9999999999999999999999999999999999999999";

fn pipeline_settings() -> Settings {
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let gate = s.gates.entry("alpha".into()).or_default();
    gate.train = true;
    gate.verdicts = vec!["linux".into()];
    s
}

fn info(number: u64, head: &str, ready: bool) -> PrInfo {
    PrInfo {
        risk_high: false,
        row: Row {
            repo: "alpha".into(),
            number,
            head: head.into(),
            draft: false,
            bot: BotState::Clean,
            unresolved: 0,
            checks: Checks::Pass,
            updated: "20261201T000000Z".into(),
            detail: Default::default(),
        },
        branch: format!("codex/q{number}-x"),
        base: "main".into(),
        note: ready.then_some(NoteState::Ready),
        ready_at: ready.then(|| "2026-12-01T00:00:00Z".into()),
        ready_cleared: None,
        url: String::new(),
        review_url: None,
    }
}

fn batch(held: u64) -> Value {
    json!({"data":{"r0":{
        "main":{"target":{"oid":MAIN}},
        "pullRequests":{"nodes":[
            {"number":7,"labels":{"nodes":[{"name":"tier-2"}]}},
            {"number":held,"labels":{"nodes":[{"name":"hold"}]}}
        ]}
    }}})
}

fn cars(table: &str) -> Vec<Value> {
    table
        .lines()
        .filter_map(|l| l.strip_prefix("# car\t"))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

async fn table(b: &Bus) -> String {
    b.state_get(state::KEY_PRS).await.unwrap().unwrap().value
}

async fn receipt(b: &Bus, sender: &str, reviewer: &str, verdict: &str) {
    let body = json!({
        "repo":"alpha","pr":7,"head":HEAD,"main":MAIN,"reviewer":reviewer,"family":"gpt",
        "model":"g","verdict":verdict,"evidence":"e","limitations":"none"
    });
    let mut n = hgl_ai_proto::Note::new(
        Seat::new(sender).unwrap(),
        Seat::new("controller").unwrap(),
        hgl_ai_proto::Kind::Receipt,
        body.to_string(),
    );
    n.repo = Some("alpha".into());
    n.issue = 7;
    n.head = Some(HEAD.into());
    b.send(&n).await.unwrap();
}

/// A train of #7 alone, #8 (held) and #9 (not Ready) listed behind it, and what the gate
/// and the builder said of #7 at its head on `main`.
async fn scene(b: &Bus, s: &Settings) {
    let car = Car {
        pr: 7,
        own: HEAD.into(),
        ready_at: "20261201T000000Z".into(),
        head: HEAD.into(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: Vec::new(),
    };
    let train = Train {
        cars: vec![car],
        ..Train::default()
    };
    b.state_put("train.alpha", &serde_json::to_string(&train).unwrap())
        .await
        .unwrap();
    b.state_put("train.order.alpha", "7 8 9").await.unwrap();
    let recipe = "repo = \"alpha\"\n[[step]]\nname = \"check\"\nrun = \"true\"\nmemcap_gb = 1\ntime = \"2m\"\n";
    let (_, rev) = hgl_ai_build::store::recipe_put(b, recipe, None)
        .await
        .unwrap();
    let key = hgl_ai_proto::build::verdict_key("alpha", 7, "linux", HEAD, MAIN, rev);
    b.state_put(&key, &format!("{HEAD} {MAIN} pass b-1 linux-1 r{rev}"))
        .await
        .unwrap();
    let outcome = Outcome::new(
        Kind::WouldMerge,
        "alpha #7 codex/q7-x ok WOULD-MERGE".into(),
        false,
        HEAD,
    )
    .approve();
    let lock = LandLock::acquire(b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    pipeline::record(b, "alpha", &lock, 7, MAIN, &outcome, "codex/q7-x")
        .await
        .unwrap();
    assert!(
        pipeline::record(b, "beta", &lock, 7, MAIN, &outcome, "")
            .await
            .is_err(),
        "a gate result is written only under its repository's lock"
    );
    lock.release().await;
    receipt(b, "r1", "r1", "clean").await;
    // Another seat's note naming r2 as the reviewer is not r2's receipt.
    receipt(b, "w9", "r2", "findings").await;
    b.state_put(state::KEY_PRS, "# read 20261201T000000Z\n")
        .await
        .unwrap();
    assert!(s.train_allowed("alpha"));
}

fn infos(head: &str) -> Vec<PrInfo> {
    vec![
        info(7, head, true),
        info(8, PUSHED, true),
        info(9, PUSHED, false),
    ]
}

#[tokio::test]
async fn the_pipeline_lists_cars_then_waiting_pull_requests_and_survives_a_restart() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = pipeline_settings();
    scene(&b, &s).await;
    assert!(
        pipeline::publish(&b, &s, &infos(HEAD), &batch(8))
            .await
            .unwrap()
    );
    let first = table(&b).await;
    assert!(first.starts_with("# read 20261201T000000Z\n# pipeline "));
    let got = cars(&first);
    assert_eq!(
        got.iter()
            .map(|c| (
                c["pr"].as_u64().unwrap(),
                c["position"].as_u64().unwrap(),
                c["car"].as_bool().unwrap(),
                c["state"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [
            (7, 1, true, "would merge"),
            (8, 2, false, "held"),
            (9, 3, false, "not entered")
        ]
    );
    assert_eq!(got[0]["receipt"], "r1 (gpt): clean");
    assert_eq!(got[0]["tier"], 2);
    assert_eq!(got[0]["builds"][0]["state"], "pass");
    assert_eq!(got[0]["builds"][0]["builder"], "linux-1");
    assert_eq!(got[1]["why"], "label hold");
    assert_eq!(got[2]["why"], "not Ready at this head");
    assert!(!first.contains("codex/q7-x"), "{first}");

    // A restarted coordinator reads the same hub: one set of lines, the same times.
    let mut value = first.clone();
    for c in &got {
        value = value.replace(c["since"].as_str().unwrap(), "20260101T000000Z");
    }
    b.state_put(state::KEY_PRS, &value).await.unwrap();
    let again = Bus::connect_url(&h.url, None).await.unwrap();
    assert!(
        pipeline::publish(&again, &s, &infos(HEAD), &batch(8))
            .await
            .unwrap()
    );
    let second = cars(&table(&again).await);
    assert_eq!(second.len(), 3);
    assert!(second.iter().all(|c| c["since"] == "20260101T000000Z"));
}

#[tokio::test]
async fn a_push_or_a_moved_main_voids_the_gate_result_receipt_and_verdict() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = pipeline_settings();
    scene(&b, &s).await;
    pipeline::publish(&b, &s, &infos(PUSHED), &batch(8))
        .await
        .unwrap();
    let car = cars(&table(&b).await).remove(0);
    assert_eq!(car["state"], "entered");
    assert_eq!(car["receipt"], Value::Null);
    assert_eq!(car["gate"], Value::Null);
    assert_eq!(car["builds"][0]["state"], "missing");

    let mut moved = batch(8);
    moved["data"]["r0"]["main"]["target"]["oid"] = PUSHED.into();
    pipeline::publish(&b, &s, &infos(HEAD), &moved)
        .await
        .unwrap();
    let car = cars(&table(&b).await).remove(0);
    assert_eq!(car["state"], "entered");
    assert_eq!(car["gate"], Value::Null);
    assert_eq!(car["builds"][0]["state"], "missing");
}

#[tokio::test]
async fn a_repository_without_receipts_shows_no_pending_review() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = pipeline_settings();
    let car = Car {
        pr: 7,
        own: PUSHED.into(),
        ready_at: "20261201T000000Z".into(),
        head: HEAD.into(),
        ahead: Some(MAIN.into()),
        merge: Some(MergeKind::Author),
        asked: None,
        asked_at: None,
        // What `request_review` records, with or without a request.
        review_asked: Some(HEAD.into()),
        rebuild: false,
        unproven: false,
        tool_merges: Vec::new(),
    };
    let train = Train {
        cars: vec![car],
        ..Train::default()
    };
    b.state_put("train.alpha", &serde_json::to_string(&train).unwrap())
        .await
        .unwrap();
    b.state_put(state::KEY_PRS, "# read 20261201T000000Z\n")
        .await
        .unwrap();
    for (receipts, want) in [(true, "waiting for review"), (false, "entered")] {
        s.gates.get_mut("alpha").unwrap().review_receipt = receipts;
        pipeline::publish(&b, &s, &infos(HEAD), &batch(8))
            .await
            .unwrap();
        assert_eq!(cars(&table(&b).await)[0]["state"], want, "{receipts}");
    }
}

#[tokio::test]
async fn a_table_written_meanwhile_is_not_overwritten() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    b.state_put(state::KEY_PRS, "# read one\n").await.unwrap();
    let read = b.state_get(state::KEY_PRS).await.unwrap().unwrap();
    b.state_put(state::KEY_PRS, "# read two\n").await.unwrap();
    assert!(
        !pipeline::store(&b, "# read one\n# pipeline x\n", read.revision)
            .await
            .unwrap()
    );
    assert_eq!(table(&b).await, "# read two\n");
}

#[tokio::test]
async fn an_acting_train_pass_keeps_what_its_gate_said() {
    use crate::train::{GateAdapter, Inspect};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = pipeline_settings();
    let pr = json!({"number":7,"state":"closed","merged":false,"merge_commit_sha":null,
        "mergeable":true,"mergeable_state":"clean","head":{"sha":HEAD,"ref":"codex/q7-x"},
        "base":{"ref":"main"},"draft":false})
    .to_string();
    let gh = FakeGh::default().on("pulls/7", &pr).on(
        "git/ref/heads/main",
        &format!("{{\"object\":{{\"sha\":\"{MAIN}\"}}}}"),
    );
    let builds = crate::gate::GateBuilds::new(Seat::new("coord").unwrap(), "test");
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let car = Car {
        pr: 7,
        own: HEAD.into(),
        ready_at: "20261201T000000Z".into(),
        head: HEAD.into(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: Vec::new(),
    };
    let mut adapter = GateAdapter {
        gh: &gh,
        settings: &s,
        bus: &b,
        repo: "alpha",
        url: "",
        builds: None,
    };
    adapter.inspect(&car, MAIN).await.unwrap();
    assert!(b.state_get("coord.gate.alpha").await.unwrap().is_none());
    adapter.builds = Some((&builds, &lock));
    adapter.inspect(&car, MAIN).await.unwrap();
    let kept = b
        .state_get("coord.gate.alpha")
        .await
        .unwrap()
        .unwrap()
        .value;
    lock.release().await;
    assert!(kept.contains("\"word\":\"BLOCKED\""), "{kept}");
}

#[tokio::test]
async fn the_coordinator_publishes_after_the_train_pass_and_keeps_it_through_the_next_round() {
    use crate::coord::{self, CoordOpts};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    s.gates.entry("alpha".into()).or_default().train = true;
    let fixture_text = fixture("coord-batch.json");
    let (infos, _, _) = coord::round(&FakeGh::default().on("graphql", &fixture_text), &s)
        .await
        .unwrap();
    let pr = infos
        .iter()
        .find(|i| i.row.repo == "alpha")
        .unwrap()
        .row
        .number;
    b.state_put("train.order.alpha", &pr.to_string())
        .await
        .unwrap();
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on(
            "query Intake",
            &crate::testutil::empty_intake(3).to_string(),
        )
        .on("graphql", &fixture_text);
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let during = std::sync::Mutex::new(Vec::new());
    for _ in 0..2 {
        coord::run_with_hook(&gh, &s, Some(&b), &opts, &mut Vec::new(), &(), || async {
            let n = cars(&table(&b).await).len();
            during.lock().unwrap().push(n);
        })
        .await
        .unwrap();
    }
    // Nothing before the first publish; the second round shows it while the train runs.
    assert_eq!(*during.lock().unwrap(), [0, 1]);
    let got = cars(&table(&b).await);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0]["pr"], pr);
}
