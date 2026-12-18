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
        labels: Vec::new(),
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
        cross_repository: false,
        base: "main".into(),
        note: ready.then_some(NoteState::Ready),
        ready_families: Vec::new(),
        ready_signers: Vec::new(),
        ready_at: ready.then(|| "2026-12-01T00:00:00Z".into()),
        ready_cleared: None,
        carried_ready_at: None,
        train_merge: None,
        train_ready_at: None,
        comment_gap: false,
        unread_ready: None,
        url: String::new(),
        review_url: None,
    }
}

fn batch(held: u64) -> Value {
    json!({"data":{"rateLimit":{"remaining":1000},"r0":{
        "main":{"target":{"oid":MAIN}},
        "pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[
            {"number":7,"headRefOid":HEAD,"labels":{"nodes":[{"name":"tier-2"}]}},
            {"number":held,"headRefOid":HEAD,"labels":{"nodes":[{"name":"hold"}]}}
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

/// Make the pipeline lines as a round does, in place of the table's.
async fn publish(b: &Bus, s: &Settings, infos: &[PrInfo], batch: &Value) {
    let round = crate::forge::github::round::parse_round(batch, &s.repos).unwrap();
    let lines = pipeline::lines(b, s, infos, &round, &table(b).await)
        .await
        .unwrap();
    b.state_put(state::KEY_PRS, &format!("# read 20261201T000000Z\n{lines}"))
        .await
        .unwrap();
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
        waiting_on: None,
        delegated: false,
        yielded_at: None,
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
    pipeline::record(b, "alpha", &lock, 7, MAIN, &outcome, "codex/q7-x", None)
        .await
        .unwrap();
    assert!(
        pipeline::record(b, "beta", &lock, 7, MAIN, &outcome, "", None)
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
    // #7 was merged into by the train: no Ready comment stands at its head.
    let mut seen_by_github = infos(HEAD);
    seen_by_github[0].ready_at = None;
    publish(&b, &s, &seen_by_github, &batch(8)).await;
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
    assert_eq!(got[0]["ready"], "20261201T000000Z");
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
    publish(&again, &s, &infos(HEAD), &batch(8)).await;
    let second = cars(&table(&again).await);
    assert_eq!(second.len(), 3);
    assert!(second.iter().all(|c| c["since"] == "20260101T000000Z"));
}

/// The preferred first car cannot displace a build. The CLI and the next
/// coordinator snapshot must agree on the suffix that actually moved.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn order_edits_move_waiting_cars_in_status_and_the_published_pipeline() {
    use crate::train::{self, OrderEdit};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let source = tempfile::tempdir().unwrap();
    let path = source.path();
    git(path, &["init", "-q", "-b", "main"]);
    git(path, &["commit", "-qm", "main", "--allow-empty"]);
    let main = git(path, &["rev-parse", "HEAD"]);
    let mut s = pipeline_settings();
    s.clone_url = path.to_str().unwrap().into();
    scene(&b, &s).await;
    let mut train = train::read(&b, "alpha").await.unwrap().train;
    let template = train.cars[0].clone();
    train.cars = [614, 670, 645, 674]
        .into_iter()
        .map(|pr| {
            let branch = format!("car-{pr}");
            git(path, &["switch", "-qc", &branch, &main]);
            git(path, &["commit", "-qm", &branch, "--allow-empty"]);
            let head = git(path, &["rev-parse", "HEAD"]);
            Car {
                pr,
                own: head.clone(),
                head,
                ..template.clone()
            }
        })
        .collect();
    // The last car already incorporates a predecessor. Its slot stays fourth,
    // but its proposed main changes and its train merge must be rebuilt.
    train.cars[3].ahead = Some(train.cars[2].head.clone());
    train.cars[3].merge = Some(MergeKind::Tool);
    b.state_put("train.alpha", &serde_json::to_string(&train).unwrap())
        .await
        .unwrap();
    let gh = FakeGh::default().on(
        "git/ref/heads/main",
        &json!({"object":{"sha":main}}).to_string(),
    );
    let rev = hgl_ai_build::store::recipe_get(&b, "alpha", None)
        .await
        .unwrap()
        .unwrap()
        .revision;
    let key =
        hgl_ai_proto::build::verdict_key("alpha", 614, "linux", &train.cars[0].head, &main, rev);
    let builder = serde_json::from_value(json!({"label":"linux-1","inbox":"builder-linux-1",
        "platform":"linux","executor":"local","reachable":true,"state":"active","slots":1,
        "busy":1,"updated_at":hgl_ai_proto::utc_now_stamp()}))
    .unwrap();
    b.builder_put(&builder).await.unwrap();
    let pair = format!("{} {}", train.cars[0].head, main);
    b.verdict_put(
        &key,
        &format!("{pair} running 20261201-081500-aaaaaa linux-1 r{rev} until=20991231T000000Z"),
    )
    .await
    .unwrap();

    let check = async |expected: [u64; 4]| {
        // Isolate the CLI's position report from GitHub gate calls.
        b.state_put("hold", "20990101T000000Z held").await.unwrap();
        let lines = train::status(&FakeGh::default(), &s, &b, "alpha")
            .await
            .unwrap();
        let mut read = batch(0);
        read["data"]["r0"]["main"]["target"]["oid"] = json!(main);
        publish(&b, &s, &[], &read).await;
        let rows = cars(&table(&b).await);
        b.state_del("hold").await.unwrap();
        let lines: Vec<_> = lines
            .into_iter()
            .filter(|line| line.starts_with('#'))
            .collect();
        assert_eq!(rows.len(), expected.len());
        assert_eq!(lines.len(), expected.len());
        let mut base = "main".to_string();
        for (i, pr) in expected.into_iter().enumerate() {
            assert_eq!(rows[i]["pr"], pr);
            assert_eq!(rows[i]["position"], i + 1);
            assert!(rows[i]["car"].as_bool().unwrap());
            assert!(
                lines[i].starts_with(&format!("#{pr} (position {}, on {base})", i + 1)),
                "{lines:?}"
            );
            base.push_str(&format!(" + #{pr}"));
        }
        lines
    };
    train::edit_order(
        &gh,
        &s,
        &b,
        "alpha",
        OrderEdit::Set(vec![645, 614, 670, 674]),
    )
    .await
    .unwrap();
    check([614, 645, 670, 674]).await;
    let rows = cars(&table(&b).await);
    assert_eq!(rows[0]["state"], "waiting for build");
    assert_eq!(rows[0]["builds"][0]["state"], "building");
    assert_eq!(rows[3]["state"], "rebuilding");
    let after = train::read(&b, "alpha").await.unwrap().train;
    assert_eq!(after.cars[0], train.cars[0]);
    assert!(after.cars[3].rebuild);

    // Neither operand needs to be in the preference list to move an admitted car.
    train::edit_order(&gh, &s, &b, "alpha", OrderEdit::Set(vec![]))
        .await
        .unwrap();
    train::edit_order(
        &gh,
        &s,
        &b,
        "alpha",
        OrderEdit::Move {
            pr: 674,
            before: 645,
        },
    )
    .await
    .unwrap();
    let lines = check([614, 674, 645, 670]).await;
    let rows = cars(&table(&b).await);
    assert_eq!(rows[1]["state"], "rebuilding");
    for i in [2, 3] {
        assert!(lines[i].contains("waiting for car ahead"));
        assert_eq!(rows[i]["state"], "waiting for car ahead");
        assert!(rows[i]["base"].is_null());
    }

    // Pass, Fail and NotRun all belong to the existing stack until the gate acts.
    for verdict in ["pass", "fail", "not-run"] {
        b.verdict_put(
            &key,
            &format!("{pair} {verdict} 20261201-081500-aaaaaa linux-1 r{rev}"),
        )
        .await
        .unwrap();
        train::edit_order(&gh, &s, &b, "alpha", OrderEdit::Set(vec![674, 614]))
            .await
            .unwrap();
        check([614, 674, 645, 670]).await;
    }
    b.verdict_del(&key).await.unwrap();
    // A pending branch merge pins its ancestry independently of build verdicts.
    let mut pending = train::read(&b, "alpha").await.unwrap().train;
    pending.pending = Some(
        serde_json::from_value(json!({
            "op":"merge", "pr":674, "from":pending.cars[1].head, "to":pending.cars[0].head
        }))
        .unwrap(),
    );
    let train_key = train::key("alpha").unwrap();
    b.state_put(&train_key, &serde_json::to_string(&pending).unwrap())
        .await
        .unwrap();
    train::edit_order(&gh, &s, &b, "alpha", OrderEdit::Set(vec![670, 674, 614]))
        .await
        .unwrap();
    check([614, 674, 670, 645]).await;
    let mut settled = train::read(&b, "alpha").await.unwrap().train;
    settled.pending = None;
    b.state_put(&train_key, &serde_json::to_string(&settled).unwrap())
        .await
        .unwrap();
    // A front landing holds its slot until its durable progress is retired.
    b.state_put("landing.alpha.614", "{}").await.unwrap();
    train::edit_order(&gh, &s, &b, "alpha", OrderEdit::Set(vec![670, 614]))
        .await
        .unwrap();
    check([614, 670, 674, 645]).await;
    b.state_del("landing.alpha.614").await.unwrap();
    train::edit_order(&gh, &s, &b, "alpha", OrderEdit::Set(vec![670, 614]))
        .await
        .unwrap();
    check([670, 614, 674, 645]).await;
    train::edit_order(&gh, &s, &b, "alpha", OrderEdit::Remove(670))
        .await
        .unwrap();
    check([614, 670, 674, 645]).await;
}

#[tokio::test]
async fn unlisted_departures_await_ready_with_the_reason_after_the_ready_queue() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = pipeline_settings();
    scene(&b, &s).await;
    let mut train = crate::train::read(&b, "alpha").await.unwrap().train;
    train.left.push(
        serde_json::from_value(
            json!({"pr":10, "why":"local build failed", "at":"20261201T010000Z"}),
        )
        .unwrap(),
    );
    b.state_put("train.alpha", &serde_json::to_string(&train).unwrap())
        .await
        .unwrap();
    let mut infos = infos(HEAD);
    infos.extend([
        info(10, HEAD, true),
        info(11, HEAD, true),
        info(12, HEAD, true),
    ]);
    infos.last_mut().unwrap().ready_at = Some("20261130T220000Z".into());
    publish(&b, &s, &infos, &batch(8)).await;
    let shown = cars(&table(&b).await);
    assert_eq!(
        shown
            .iter()
            .map(|row| row["pr"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [7, 8, 9, 12, 11, 10]
    );
    assert_eq!(shown[5]["state"], "waiting for Ready");
    assert!(
        shown[5]["why"]
            .as_str()
            .unwrap()
            .contains("local build failed")
    );
}

#[tokio::test]
async fn a_push_or_a_moved_main_voids_the_gate_result_receipt_and_verdict() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = pipeline_settings();
    scene(&b, &s).await;
    publish(&b, &s, &infos(PUSHED), &batch(8)).await;
    let car = cars(&table(&b).await).remove(0);
    assert_eq!(car["state"], "entered");
    assert_eq!(car["receipt"], Value::Null);
    assert_eq!(car["gate"], Value::Null);
    assert_eq!(car["builds"][0]["state"], "missing");

    let mut moved = batch(8);
    moved["data"]["r0"]["main"]["target"]["oid"] = PUSHED.into();
    publish(&b, &s, &infos(HEAD), &moved).await;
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
        waiting_on: None,
        delegated: false,
        yielded_at: None,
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
        publish(&b, &s, &infos(HEAD), &batch(8)).await;
        assert_eq!(cars(&table(&b).await)[0]["state"], want, "{receipts}");
    }
}

#[tokio::test]
async fn gate_results_written_at_once_are_never_lost_silently() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let outcome = Outcome::new(Kind::Wait, "alpha #7 x WAIT".into(), true, HEAD);
    for round in 0..20u64 {
        let (a, c) = (round * 2 + 1, round * 2 + 2);
        let (first, second) = tokio::join!(
            pipeline::record(&b, "alpha", &lock, a, MAIN, &outcome, "", None),
            pipeline::record(&b, "alpha", &lock, c, MAIN, &outcome, "", None),
        );
        assert!(first.is_ok() || second.is_ok(), "{first:?} {second:?}");
        let kept = b
            .state_get("coord.gate.alpha")
            .await
            .unwrap()
            .unwrap()
            .value;
        for (pr, wrote) in [(a, first.is_ok()), (c, second.is_ok())] {
            assert_eq!(kept.contains(&format!("\"pr\":{pr},")), wrote, "{kept}");
        }
    }
    lock.release().await;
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
        waiting_on: None,
        delegated: false,
        yielded_at: None,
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
async fn the_coordinator_writes_the_pipeline_with_its_table_before_the_train_pass() {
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
        .find(|i| i.row.repo == "alpha" && i.ready_at.is_none() && !i.row.draft)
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
    coord::run_with_hook(&gh, &s, Some(&b), &opts, &mut Vec::new(), &(), || async {
        let shown = table(&b).await;
        during.lock().unwrap().push(shown);
        // Removing the override in the pass leaves the already published table intact.
        b.state_put("train.order.alpha", " ").await.unwrap();
    })
    .await
    .unwrap();
    let during = during.into_inner().unwrap().remove(0);
    assert_eq!(cars(&during).len(), 2, "{during}");
    assert_eq!(cars(&during)[0]["pr"], pr);
    assert_eq!(table(&b).await, during);
    // The next round's table has what the pass left.
    coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(
        cars(&table(&b).await)
            .iter()
            .map(|c| c["pr"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [11]
    );
}

/// The state `observe` gives one verdict, after the hub is given an intent, a value and a
/// run as the gate and a builder write them.
#[tokio::test]
async fn a_build_reads_as_the_gate_would_take_it() {
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::{BuildJob, BuildStatus, BuilderRecord, Platform, builder_inbox};
    use sha2::{Digest, Sha256};

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let rev = 1;
    let builder = BuilderRecord {
        running_version: String::new(),
        running_commit: None,
        started_at: String::new(),
        pid: None,
        projected_bases: true,
        measurement_jobs: true,
        recipe_schema: None,
        power: Default::default(),
        label: "linux-1".into(),
        inbox: builder_inbox("linux-1").unwrap(),
        platform: Platform::Linux,
        arch: String::new(),
        image_digest: None,
        executor: "local".into(),
        proxy: None,
        reachable: true,
        reason: None,
        state: "active".into(),
        slots: 1,
        queue: None,
        change_slots: Vec::new(),
        busy: 0,
        free_gb: None,
        toolchains: Default::default(),
        missing_toolchains: Default::default(),
        sdks: None,
        hgraph_sdk_tags: None,
        provisions: Default::default(),
        updated_at: hgl_ai_proto::utc_now_stamp(),
        restarts: None,
        outgoing: None,
        waiting: None,
        takeover_pending: false,
        step_mode: None,
        remote_boot: None,
        restart_window: None,
    };
    b.builder_put(&builder).await.unwrap();

    // One verdict per pull request number, each of its own head.
    let case = async |n: u64,
                      value: Option<&str>,
                      run: Option<BuildStatus>,
                      exhausted: bool,
                      label: &str| {
        let head = format!("{n:040x}");
        let id = hgl_ai_proto::build::new_build_id();
        let intent = json!({
            "asked": {"head": head, "main": MAIN, "recipe": rev, "id": id,
                      "builder": label, "asks": 2},
            "sent": true, "exhausted": exhausted, "pr": n, "name": "linux"
        });
        let pair = Sha256::digest(format!("alpha {head} {MAIN} r{rev} linux"));
        b.state_put(
            &format!("gate.build.{}", hex::encode(&pair[..16])),
            &intent.to_string(),
        )
        .await
        .unwrap();
        if let Some(value) = value {
            let key = hgl_ai_proto::build::verdict_key("alpha", n, "linux", &head, MAIN, rev);
            let value = value.replace("ID", &id);
            b.state_put(&key, &format!("{head} {MAIN} {value}"))
                .await
                .unwrap();
        }
        if let Some(status) = run {
            let job = BuildJob {
                measurement: false,
                worktree_trigger: None,
                at_ready: false,
                train_base: Vec::new(),
                v: hgl_ai_proto::build::BUILD_VERSION,
                id: id.clone(),
                repo: "alpha".into(),
                head: head.clone(),
                base: Some(MAIN.into()),
                issue: n,
                steps: None,
                recipe_rev: None,
                keep_going: false,
                cold: false,
                worktree: false,
                source: None,
                verdict: Some("linux".into()),
                full: false,
                reply_to: hgl_ai_proto::build::reply_seat(&id).unwrap(),
                notify: None,
                requester: "test".into(),
            };
            let mut summary = request::queued(&job, &builder);
            summary.status = status;
            store::run_update(&b, &summary, 0).await.unwrap();
        }
        crate::builds::observe(&b, "alpha", n, "linux", &head, MAIN, rev)
            .await
            .unwrap()
            .state
    };
    let running = "running ID linux-1 r1 until=20991231T000000Z";
    // A retry runs while the value left is an earlier attempt's.
    for old in [
        "not-run 20260101-000000-aaaaaa linux-1 r1 no tool",
        "running 20260101-000000-aaaaaa linux-1 r1 until=20260101T000000Z",
    ] {
        let n = if old.starts_with("not") { 1 } else { 2 };
        let state = case(n, Some(old), Some(BuildStatus::Running), false, "linux-1").await;
        assert_eq!(state, "building", "{old}");
    }
    let queued = case(3, None, Some(BuildStatus::Queued), false, "linux-1").await;
    assert_eq!(queued, "queued");
    let building = case(4, Some(running), None, false, "linux-1").await;
    assert_eq!(building, "building");
    // Ended without its verdict, given up on, or its builder gone.
    for (n, status) in [(5, BuildStatus::Pass), (6, BuildStatus::Fail)] {
        let state = case(n, None, Some(status), false, "linux-1").await;
        assert_eq!(state, "missing", "{status:?}");
    }
    assert_eq!(case(7, None, None, true, "linux-1").await, "not run");
    assert_eq!(case(8, None, None, false, "gone-1").await, "missing");
    let passed = case(9, Some("pass ID linux-1 r1"), None, false, "linux-1").await;
    assert_eq!(passed, "pass");
}
