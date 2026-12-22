//! `unskip` gives an event at its first place, after later ones were taken.
use super::*;
use hgl_ai_kit::{Ctx, Place, Unit};

const NEXT: &str = "3333333333333333333333333333333333333333";
const LAST: &str = "4444444444444444444444444444444444444444";
const REPO: &str = "hgl-ai";

pub(super) struct Stream {
    landed: Value,
    built: Value,
    missing: Value,
    verdict: Value,
}
impl Stream {
    pub(super) fn new() -> Self {
        let mut s = Self {
            landed: example("lander/evt.lander.landed.v1.examples/ok/by-rules"),
            built: example("builder/evt.builder.built.v1.examples/ok/gate-pass-retried"),
            missing: example("builder/evt.builder.not_run.v1.examples/ok/no-builder"),
            verdict: example("tester/evt.tester.verdict.v1.examples/ok/gate-pass"),
        };
        for m in [&mut s.built, &mut s.missing, &mut s.verdict] {
            m["body"]["purpose"] = json!("artifact");
            m["body"]["unit"] = json!("builder");
            m["body"]["arch"] = json!("x86_64");
            m["body"]["head"] = json!(MAIN);
        }
        for m in [&mut s.built, &mut s.missing] {
            m["body"]["version"] = json!(MAIN);
        }
        s.verdict["body"]["build"] = json!(BUILD);
        s
    }
    fn missing_run(&self) -> Value {
        let mut missing = self.missing.clone();
        for key in ["kind", "build"] {
            missing["body"][key] = self.verdict["body"][key].clone();
        }
        missing["env"]["kind"] = json!("evt.tester.not_run");
        missing
    }
    fn message(m: &Value, seq: u64) -> Message {
        Message {
            env: serde_json::from_value(m["env"].clone()).unwrap(),
            body: m["body"].clone(),
            place: Place::new("EVT", seq),
        }
    }
    pub(super) fn land(&self, seq: u64, version: &str, units: &[&str]) -> Message {
        let mut m = self.landed.clone();
        m["body"]["merge"]["resulting_main"] = json!(version);
        m["body"]["units"] = units
            .iter()
            .map(|unit| json!({"unit":unit,"platforms":["linux-x86_64"]}))
            .collect();
        Self::message(&m, seq)
    }
    fn result(m: &Value, seq: u64, id: &str, status: &str) -> Message {
        let mut m = m.clone();
        m["body"]["id"] = json!(id);
        if status != "not-run" {
            m["body"]["status"] = json!(status);
        }
        Self::message(&m, seq)
    }
}

// Every order of delivery ends in the state of the first one.
fn same_in_any_order(events: &[Message]) -> Plan {
    let run = |order: &[usize]| {
        let mut p = Plan {
            places: Some(Default::default()),
            ..Default::default()
        };
        for i in order {
            p.ingest(&events[*i], REPO);
        }
        p
    };
    let all: Vec<_> = (0..events.len()).collect();
    let expected = run(&all);
    // The set keeps two histories by when it learned of them.
    let facts = |p: &Plan| {
        let mut v = json!(p);
        v.as_object_mut().unwrap().remove("fences");
        v.as_object_mut().unwrap().remove("superseded_runs");
        v
    };
    for late in 0..events.len() {
        let mut order = all.clone();
        order.remove(late);
        order.push(late);
        let mut p = run(&order);
        assert_eq!(facts(&p), facts(&expected), "event {late} last");
        // A copy of any event changes nothing at all.
        let before = json!(p);
        for event in events {
            p.ingest(event, REPO);
        }
        assert_eq!(json!(p), before, "copies after event {late}");
    }
    expected
}

#[test]
fn a_late_landing_keeps_the_newer_one_of_its_unit() {
    let s = Stream::new();
    let p = same_in_any_order(&[
        s.land(1, MAIN, &["builder"]),
        s.land(2, NEXT, &["tester"]),
        s.land(3, LAST, &["builder"]),
    ]);
    assert_eq!(p.main, LAST);
    assert_eq!(p.wanted["builder"], LAST);
    assert_eq!(p.wanted["tester"], NEXT);
    assert_eq!(p.landed["builder"].len(), 2);
}

#[test]
fn a_late_landing_reaches_the_release_that_packed_it() {
    let s = Stream::new();
    let first = s.land(1, OLD, &["builder", "tester"]);
    let skipped = s.land(2, MAIN, &["builder"]);
    let release = s.land(3, NEXT, &["release"]);
    let later = s.land(4, LAST, &["builder"]);
    let mut p = Plan {
        places: Some(Default::default()),
        ..Default::default()
    };
    for event in [&first, &release, &later, &skipped] {
        p.ingest(event, REPO);
    }
    let inputs = &p.release_inputs[NEXT];
    assert_eq!(inputs["builder"], MAIN);
    assert_eq!(inputs["tester"], OLD);
    assert_eq!(p.main_versions["builder"], LAST);
    // The release itself comes last. What it packed of a unit that moved
    // on since is not certain, so the snapshot does not name it.
    let mut p = Plan {
        places: Some(Default::default()),
        ..Default::default()
    };
    for event in [&first, &skipped, &later, &release] {
        p.ingest(event, REPO);
    }
    assert_eq!(p.release_inputs[NEXT].get("builder"), None);
    assert_eq!(p.release_inputs[NEXT]["tester"], OLD);
}

#[test]
fn a_late_result_never_replaces_a_newer_attempt() {
    let s = Stream::new();
    let p = same_in_any_order(&[
        Stream::result(&s.built, 1, BUILD, "pass"),
        Stream::result(&s.built, 2, FRESH_BUILD, "fail"),
        Stream::result(&s.verdict, 3, RUN, "pass"),
        Stream::result(&s.verdict, 4, FRESH_RUN, "fail"),
    ]);
    let latest = p.artifact("builder", MAIN, "linux-x86_64", None);
    assert!(latest.unwrap_err().to_string().contains(FRESH_BUILD));
    assert_eq!(p.runs[BUILD], FRESH_RUN);
    assert!(p.verdicts.contains_key(RUN));
}

#[test]
fn a_copy_of_an_event_does_not_rank_its_attempt_or_landing() {
    let s = Stream::new();
    let p = same_in_any_order(&[
        Stream::result(&s.built, 1, BUILD, "pass"),
        Stream::result(&s.built, 2, FRESH_BUILD, "fail"),
        Stream::result(&s.built, 3, BUILD, "pass"),
    ]);
    let latest = p.artifact("builder", MAIN, "linux-x86_64", None);
    assert!(latest.unwrap_err().to_string().contains(FRESH_BUILD));
    // A build that was not run ranks from then on.
    let p = same_in_any_order(&[
        Stream::result(&s.missing, 1, BUILD, "not-run"),
        Stream::result(&s.built, 2, FRESH_BUILD, "fail"),
        Stream::result(&s.built, 3, BUILD, "pass"),
    ]);
    let latest = p.artifact("builder", MAIN, "linux-x86_64", None);
    assert!(latest.unwrap_err().to_string().contains(FRESH_BUILD));
    let p = same_in_any_order(&[
        Stream::result(&s.verdict, 1, RUN, "pass"),
        Stream::result(&s.verdict, 2, FRESH_RUN, "fail"),
        Stream::result(&s.verdict, 3, RUN, "pass"),
    ]);
    assert_eq!(p.runs[BUILD], FRESH_RUN);
    // The one that counts again did not run, so its retry is due again.
    let p = same_in_any_order(&[
        Stream::result(&s.verdict, 1, RUN, "pass"),
        Stream::result(&s.missing_run(), 2, FRESH_RUN, "not-run"),
        Stream::result(&s.verdict, 3, RUN, "pass"),
    ]);
    assert_eq!(p.runs[BUILD], FRESH_RUN);
    assert_eq!(p.retries[FRESH_RUN], "tester");
    let p = same_in_any_order(&[
        s.land(1, MAIN, &["builder"]),
        s.land(2, NEXT, &["builder"]),
        s.land(3, MAIN, &["builder"]),
    ]);
    assert_eq!(p.wanted["builder"], NEXT);
    assert_eq!(p.main_versions["builder"], NEXT);
}

#[test]
fn a_late_not_run_asks_for_nothing_once_a_newer_run_has_a_verdict() {
    let s = Stream::new();
    let missing = s.missing_run();
    let mut p = Plan {
        places: Some(Default::default()),
        ..Default::default()
    };
    let pass = Stream::result(&s.verdict, 2, FRESH_RUN, "pass");
    p.ingest(&pass, REPO);
    p.ingest(&Stream::result(&missing, 1, RUN, "not-run"), REPO);
    assert_eq!(p.runs[BUILD], FRESH_RUN);
    assert!(p.retries.is_empty());
    // Its own verdict, from a retry, is then history as well.
    p.ingest(&Stream::result(&s.verdict, 3, RUN, "fail"), REPO);
    assert_eq!(p.runs[BUILD], FRESH_RUN);
}

#[test]
fn a_changed_result_is_replaced_only_by_a_later_event() {
    let s = Stream::new();
    let mut p = Plan {
        places: Some(Default::default()),
        ..Default::default()
    };
    let mut second = s.built.clone();
    second["body"]["steps"][0]["wall_ms"] = json!(12345);
    p.ingest(&Stream::result(&second, 2, BUILD, "pass"), REPO);
    let evidence = p.builds[BUILD].evidence.clone();
    p.ingest(&Stream::result(&s.built, 1, BUILD, "pass"), REPO);
    assert_eq!(p.builds[BUILD].evidence, evidence);
    p.ingest(&Stream::result(&s.built, 3, BUILD, "pass"), REPO);
    assert_ne!(p.builds[BUILD].evidence, evidence);
}

// The service handles an event again exactly as the kit gives it.
async fn give_again(f: &Fleet, m: &Message) {
    let key = Credential::generate("signer").unwrap();
    let opts = Options {
        contracts: f.opts.contracts.clone(),
        repo: f.opts.repo.clone(),
        host: f.opts.host.clone(),
        keys: HostKeys {
            install: vec![key.public_key()],
            restart: vec![],
        },
        manifests: f.opts.manifests.clone(),
        hub: String::new(),
        credential: PathBuf::new(),
        agent: None,
        signer: None,
        file: f.opts.file.clone(),
    };
    let deploy = Deploy::new(opts, key.keypair()).unwrap();
    let ctx = Ctx {
        unit: "deploy".into(),
        hub: f.clients["deploy"].clone(),
    };
    let handled = deploy.handle(&ctx, m).await;
    assert!(
        matches!(handled, hgl_ai_kit::Handled::Done),
        "{:?}",
        m.env.kind
    );
}

// Take an event out of the set, as if it had been set aside.
async fn forget(f: &Fleet, change: impl FnOnce(&mut Value)) {
    let h = f.hub("deploy");
    let mut d = h.doc_get(SET).await.unwrap().unwrap();
    change(&mut d.value);
    h.doc_update(SET, d.value, d.revision).await.unwrap();
}

async fn build_message(f: &Fleet, seq: u64) -> Message {
    let mut body = f.work("builder", "build", BUILD).await;
    body.as_object_mut().unwrap().remove("asked");
    let mut m = example("builder/evt.builder.built.v1.examples/ok/gate-pass-retried");
    m["body"] = body;
    Stream::message(&m, seq)
}

// The place of an event, by what it gave.
fn place_of(places: &Value, map: &str, id: &str) -> u64 {
    places[map][id].as_u64().unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_failure_outlives_a_prune_while_its_build_is_set_aside() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let places = json!(f.tick().await.places);
    let (build, run) = (
        place_of(&places, "builds", BUILD),
        place_of(&places, "verdicts", RUN),
    );
    // The build and its first run were set aside. A later run failed.
    forget(&f, |set| {
        for map in ["builds", "runs", "verdicts"] {
            set[map] = json!({});
            set["places"][map] = json!({});
        }
        set["flight"] = Value::Null;
    })
    .await;
    let mut failed = f.work("tester", "run", RUN).await;
    failed["id"] = json!(FRESH_RUN);
    failed["status"] = json!("fail");
    f.result(failed).await;
    for _ in 0..2 {
        assert_eq!(f.tick().await.runs[BUILD], FRESH_RUN);
    }
    give_again(&f, &build_message(&f, build).await).await;
    give_again(&f, &verdict_message(&f, run).await).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.unbuilt.is_empty());
    assert_eq!(p.runs[BUILD], FRESH_RUN);
    assert!(p.stalled["builder"].contains(FRESH_RUN), "{:?}", p.stalled);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn results_outlive_a_prune_while_their_landing_is_set_aside() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let places = json!(f.tick().await.places);
    let at = place_of(&places["landings"], "builder", MAIN);
    forget(&f, |set| {
        for map in ["landed", "wanted", "main_versions", "units"] {
            set[map] = json!({});
        }
        for map in ["landings", "wanted", "main_versions"] {
            set["places"][map] = json!({});
        }
        set["flight"] = Value::Null;
    })
    .await;
    for _ in 0..2 {
        let p = f.tick().await;
        assert!(p.flight.is_none() && p.verdicts.contains_key(RUN));
    }
    give_again(&f, &Stream::new().land(at, MAIN, &["builder"])).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
    running.stop().await.unwrap();
}

async fn verdict_message(f: &Fleet, seq: u64) -> Message {
    let mut body = f.work("tester", "run", RUN).await;
    body.as_object_mut().unwrap().remove("asked");
    body["word"] = body["status"].clone();
    let mut m = example("tester/evt.tester.verdict.v1.examples/ok/gate-pass");
    m["body"] = body;
    Stream::message(&m, seq)
}

#[tokio::test(start_paused = true)]
async fn a_verdict_given_after_newer_events_still_lets_the_unit_roll() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let place = f.tick().await.places.unwrap();
    let seq = json!(place)["verdicts"][RUN].as_u64().unwrap();
    // The operator skipped the verdict, and events went on.
    forget(&f, |set| {
        for map in ["runs", "verdicts"] {
            set[map] = json!({});
            set["places"][map] = json!({});
        }
        set["flight"] = Value::Null;
    })
    .await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.seq > seq);
    let verdict = verdict_message(&f, seq).await;
    give_again(&f, &verdict).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
    // The same event again changes nothing, not even the revision.
    let revision = f
        .hub("deploy")
        .doc_get(SET)
        .await
        .unwrap()
        .unwrap()
        .revision;
    give_again(&f, &verdict).await;
    let after = f.hub("deploy").doc_get(SET).await.unwrap().unwrap();
    assert_eq!(after.revision, revision);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_older_service_left_no_places_so_older_events_change_nothing() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    f.pin(&["builder"]).await;
    f.tick().await;
    forget(&f, |set| {
        set.as_object_mut().unwrap().remove("places");
        set["wanted"]["builder"] = json!(OLD);
    })
    .await;
    let s = Stream::new();
    give_again(&f, &s.land(1, NEXT, &["builder"])).await;
    let (p, _) = Plan::load(f.hub("deploy")).await.unwrap();
    assert_eq!(p.wanted["builder"], OLD);
    assert_eq!(p.main, MAIN);
    assert!(p.landed["builder"].contains_key(NEXT));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_landing_given_after_a_rollback_does_not_undo_it() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    f.pin(&["builder"]).await;
    f.tick().await;
    let s = Stream::new();
    let (mut p, rev) = Plan::load(f.hub("deploy")).await.unwrap();
    let seq = p.seq;
    p.ingest(&s.land(1, OLD, &["builder"]), REPO);
    p.save(f.hub("deploy"), rev).await.unwrap();
    let h = f.hub("deploy");
    let roll = Draft::new("req.deploy.roll", json!({"unit":"builder","version":OLD}));
    let until = h.clock().now() + chrono::Duration::seconds(30);
    h.request(roll, until).await.unwrap();
    assert_eq!(f.tick().await.wanted["builder"], OLD);
    give_again(&f, &s.land(seq + 1, NEXT, &["builder"])).await;
    let p = f.tick().await;
    assert_eq!(p.wanted["builder"], OLD);
    assert_eq!(p.main_versions["builder"], NEXT);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_late_tick_starts_no_second_round() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let first = f.tick().await;
    let mut m = example("scheduler/evt.scheduler.tick.v1.examples/ok/slot");
    m["env"]["id"] = json!("late");
    give_again(&f, &Stream::message(&m, first.seq - 1)).await;
    let (p, _) = Plan::load(f.hub("deploy")).await.unwrap();
    assert_eq!((p.tick, p.last_round), (first.tick, first.last_round));
    running.stop().await.unwrap();
}
