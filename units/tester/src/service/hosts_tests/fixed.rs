//! A fixed main: who takes its handoff, and what is said of its one run.
use super::*;
use crate::build::{StepSummary, Tests};

const BUILD: &str = "20261231-192000-aa0001";
const RUN: &str = "20261231-193000-bb0001";

/// The passing build and its event.
fn handoff(two: &Two) -> (Value, Value) {
    (
        two.example("doc.builder.build.v5", "passed.json"),
        two.example("evt.builder.built.v5", "main.json"),
    )
}

/// The same change of both, as the builder makes it.
fn both(pair: &mut (Value, Value), edit: impl Fn(&mut Value)) {
    edit(&mut pair.0);
    edit(&mut pair.1["body"]);
}

async fn save(two: &Two, build: &Value) {
    let name = format!("{}{BUILD}", lane::BUILDS);
    let builder = two.p.connect("builder");
    builder.doc_create(&name, build.clone()).await.unwrap();
}

async fn take(h: &Bus, t: &Tester, event: &Value) -> Handled {
    t.handle(&ctx(h), &message(event)).await
}

async fn saved(h: &Bus) -> Value {
    get(h.as_ref(), RUN).await.unwrap().value
}

/// What the tester published, each held to its contract and to the main envelope.
fn told(two: &mut Two) -> Vec<Value> {
    let sent = two.p.hub.stored().into_iter().map(|m| m.decode().unwrap());
    let told: Vec<_> = sent
        .filter(|m| m.env.kind.starts_with("evt.tester."))
        .map(|m| m.to_json())
        .collect();
    for m in &told {
        let id = format!("{}.v{}", m["env"]["kind"].as_str().unwrap(), m["env"]["v"]);
        let mut errors = two.p.contracts.check(&id, m);
        errors.extend(two.p.contracts.check_value("main-envelope.v1", &m["env"]));
        assert!(errors.is_empty(), "{errors:?} {m}");
    }
    told
}

fn kinds(told: &[Value]) -> Vec<String> {
    let of = |m: &Value| {
        let event = m["body"]["event"].as_str().unwrap_or_default();
        format!("{} {event}", m["env"]["kind"].as_str().unwrap())
    };
    told.iter().map(|m| of(m).trim().to_owned()).collect()
}

fn check_record(two: &mut Two, r: &Value) {
    let errors = two.p.contracts.check_value("doc.tester.run.v3", r);
    assert!(errors.is_empty(), "{errors:?} {r}");
    crate::asker::of(r).unwrap();
}

/// The run has started and its steps ended as `rows` say.
async fn end(h: &Bus, t: &Tester, status: BuildStatus, rows: Vec<StepSummary>) {
    let w = &t.jobs;
    let row = w.begin(h.as_ref(), RUN, None).await.unwrap().unwrap();
    let mut summary: Summary = serde_json::from_value(row.value).unwrap();
    summary.status = status;
    summary.recipe_rev = Some(3);
    summary.steps = rows;
    w.finish(h.as_ref(), RUN, &Ok(summary)).await.unwrap();
}

fn step(name: &str, status: StepStatus, tests: Option<(u64, u64, u64)>) -> StepSummary {
    let mut row = StepSummary::new(name, status);
    row.tests = tests.map(|(passed, failed, skipped)| Tests {
        passed,
        failed,
        skipped,
        failures: Vec::new(),
    });
    row
}

fn started(mut row: StepSummary) -> StepSummary {
    row.start_offset_ms = Some(1);
    row
}

#[tokio::test(start_paused = true)]
async fn the_reserved_run_is_claimed_once_by_all_testers_and_publications() {
    let mut two = Two::new();
    let (a, first) = two.tester("test-a", linux(), &[("test-b", linux())]);
    let (b, second) = two.tester("test-b", linux(), &[("test-a", linux())]);
    let (build, event) = handoff(&two);
    save(&two, &build).await;
    assert!(matches!(take(&a, &first, &event).await, Handled::Done));
    let claimed = get(a.as_ref(), RUN).await.unwrap();
    assert_eq!(claimed.value["status"], "queued");
    assert_eq!(claimed.value["asked"]["event"]["body"], event["body"]);
    check_record(&mut two, &claimed.value);
    let mut again = event.clone();
    again["env"]["time"] = "20270102T192000Z".into();
    for (h, t) in [(&a, &first), (&b, &second)] {
        for event in [&event, &again] {
            assert!(matches!(take(h, t, event).await, Handled::Done));
        }
    }
    assert_eq!(
        get(a.as_ref(), RUN).await.unwrap().revision,
        claimed.revision
    );
    assert_eq!(records(a.as_ref()).await.unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn another_handoff_cannot_take_a_reserved_run() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let mut pair = handoff(&two);
    save(&two, &pair.0).await;
    assert!(matches!(take(&h, &t, &pair.1).await, Handled::Done));
    let before = saved(&h).await;
    let other = "20261231-192000-aa0002";
    both(&mut pair, |b| b["id"] = other.into());
    pair.0["asked"]["request"]["body"]["id"] = other.into();
    let name = format!("{}{other}", lane::BUILDS);
    let builder = two.p.connect("builder");
    builder.doc_create(&name, pair.0.clone()).await.unwrap();
    assert!(matches!(take(&h, &t, &pair.1).await, Handled::Refused(_)));
    assert_eq!(saved(&h).await, before);
}

#[tokio::test(start_paused = true)]
async fn an_event_that_its_build_does_not_bear_out_starts_nothing() {
    let other_sha = "3333333333333333333333333333333333333333";
    let row = json!({"name":"lib","mode":"plain","status":"missing",
        "key":"5555555555555555555555555555555555555555555555555555555555555555"});
    let edits = [
        ("/env/sender", json!("builder.build-b")),
        ("/env/about", json!({"repo":"other"})),
        ("/env/about", json!({"head":other_sha})),
        ("/env/about", json!({"repo":"demo","issue":7})),
        ("/body/repo", json!("other")),
        ("/body/head", json!(other_sha)),
        ("/body/checkout_sha", json!(other_sha)),
        ("/body/tree", json!(other_sha)),
        ("/body/unit", json!("kit")),
        ("/body/batch", json!("another")),
        ("/body/ask", json!("another")),
        ("/body/main_head", json!(other_sha)),
        ("/body/handoff/run", json!("20261231-193000-bb0009")),
        ("/body/handoff/test_plan/0/name", json!("other")),
        ("/body/handoff/test_plan", json!([])),
        ("/body/resources", json!([row])),
    ];
    for (at, value) in edits {
        let mut two = Two::new();
        let (h, t) = two.tester("test-a", linux(), &[]);
        let (build, mut event) = handoff(&two);
        save(&two, &build).await;
        let (parent, key) = at.rsplit_once('/').unwrap();
        let parent = event.pointer_mut(parent).unwrap();
        match key.parse::<usize>() {
            Ok(n) => parent[n] = value,
            Err(_) => parent[key] = value,
        }
        let done = take(&h, &t, &event).await;
        assert!(matches!(done, Handled::Refused(_)), "{at}");
        assert!(records(h.as_ref()).await.unwrap().is_empty(), "{at}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_build_record_that_is_missing_or_contradicts_itself_starts_nothing() {
    let bad = |two: &Two| {
        let dir = two.e.roots()[0].join("builder/doc.builder.build.v5.examples/reader-bad");
        let text = std::fs::read_to_string(dir.join("request-head-mismatch.json")).unwrap();
        serde_json::from_str::<Value>(&text).unwrap()
    };
    for n in 0..5 {
        let mut two = Two::new();
        let (h, t) = two.tester("test-a", linux(), &[]);
        let (mut build, event) = handoff(&two);
        let request = &mut build["asked"]["request"];
        match n {
            0 => {}
            1 => request["env"]["id"] = "another".into(),
            2 => request["body"]["id"] = "20261231-192000-aa0009".into(),
            3 => request["body"]["arch"] = "aarch64".into(),
            _ => {
                let bad = bad(&two);
                let name = format!("{}{}", lane::BUILDS, field(&bad, "id").unwrap());
                assert!(t.jobs.lane.judge_build(&name, &bad).is_some());
                request["env"]["sender"] = "lander".into();
            }
        }
        if n > 0 {
            save(&two, &build).await;
        }
        let done = take(&h, &t, &event).await;
        assert!(matches!(done, Handled::Refused(_)), "{n}");
        assert!(records(h.as_ref()).await.unwrap().is_empty(), "{n}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_main_build_starts_no_test() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let event = two.example("evt.builder.built.v5", "failed-step.json");
    assert!(matches!(take(&h, &t, &event).await, Handled::Done));
    assert!(records(h.as_ref()).await.unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn each_verdict_has_the_totals_of_its_steps_and_is_followed_by_the_end() {
    use StepStatus::{Fail, Pass, Skipped};
    let run = |status, steps, tests, passed, reason| (status, steps, tests, passed, reason);
    let cases = [
        run(
            BuildStatus::Pass,
            vec![step("unit", Pass, Some((3, 0, 1)))],
            json!({"passed":3,"failed":0,"skipped":1,"unreported_steps":0}),
            true,
            None,
        ),
        run(
            BuildStatus::Pass,
            vec![step("unit", Pass, None)],
            json!({"passed":0,"failed":0,"skipped":0,"unreported_steps":1}),
            true,
            None,
        ),
        run(
            BuildStatus::Fail,
            vec![step("unit", Fail, Some((3, 2, 0)))],
            json!({"passed":3,"failed":2,"skipped":0,"unreported_steps":0}),
            false,
            Some("failed: unit"),
        ),
        run(
            BuildStatus::Fail,
            vec![started(step("unit", Fail, None))],
            json!({"passed":0,"failed":0,"skipped":0,"unreported_steps":1}),
            false,
            Some("failed: unit"),
        ),
        // Its command could not start, so it ran nothing.
        run(
            BuildStatus::Fail,
            vec![step("unit", Fail, None)],
            json!({"passed":0,"failed":0,"skipped":0,"unreported_steps":0}),
            false,
            Some("failed: unit"),
        ),
    ];
    for (status, mut steps, tests, passed, reason) in cases {
        let mut two = Two::new();
        let (h, t) = two.tester("test-a", linux(), &[]);
        let (build, event) = handoff(&two);
        save(&two, &build).await;
        take(&h, &t, &event).await;
        steps.push(step("nightly", Skipped, None));
        end(&h, &t, status, steps).await;
        let r = saved(&h).await;
        check_record(&mut two, &r);
        assert_eq!(r["tests"], tests);
        assert_eq!(r["reason"].as_str(), reason);
        // The plan says why, and the row repeats it.
        assert_eq!(r["steps"][1]["reason"], "requires nightly trigger");
        let told = told(&mut two);
        let order = [
            "evt.tester.run started",
            "evt.tester.verdict",
            "evt.tester.run ended",
        ];
        assert_eq!(kinds(&told), order);
        assert_eq!(told[0]["body"]["by"], "operator");
        let (verdict, end) = (&told[1]["body"], &told[2]["body"]);
        assert_eq!(verdict["tests"], r["tests"]);
        assert_eq!(verdict["steps"], r["steps"]);
        assert_eq!(end["passed"], passed);
        for k in ["passed", "failed", "skipped"] {
            assert_eq!(end["counts"][k], tests[k]);
        }
        // A restart after the last send says nothing twice.
        t.jobs.recover(h.as_ref(), RUN).await.unwrap();
        assert_eq!(two.p.hub.stored().len(), 3);
    }
}

#[tokio::test(start_paused = true)]
async fn a_result_without_every_row_of_the_plan_is_no_verdict() {
    let pass = || step("unit", StepStatus::Pass, Some((1, 0, 0)));
    let skip = |name: &str| step(name, StepStatus::Skipped, None);
    for steps in [
        vec![pass()],
        vec![skip("nightly"), pass()],
        vec![skip("unit"), skip("nightly")],
        vec![pass(), pass()],
    ] {
        let mut two = Two::new();
        let (h, t) = two.tester("test-a", linux(), &[]);
        let (build, event) = handoff(&two);
        save(&two, &build).await;
        take(&h, &t, &event).await;
        end(&h, &t, BuildStatus::Pass, steps).await;
        let r = saved(&h).await;
        check_record(&mut two, &r);
        assert_eq!(r["status"], "not-run");
        let told = told(&mut two);
        assert_eq!(
            kinds(&told),
            ["evt.tester.run started", "evt.tester.not_run"]
        );
    }
}

/// Through the whole job: a build without tests needs no pack.
#[tokio::test(start_paused = true)]
async fn an_empty_plan_ends_as_skipped() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let mut pair = handoff(&two);
    both(&mut pair, |b| b["handoff"]["test_plan"] = json!([]));
    save(&two, &pair.0).await;
    take(&h, &t, &pair.1).await;
    let (cancel, begun) = (Cancel::default(), AtomicBool::new(false));
    let mut held = None;
    let job = t.jobs.run_job(h.clone(), RUN, &cancel, &begun, &mut held);
    job.await.unwrap();
    let r = saved(&h).await;
    check_record(&mut two, &r);
    assert_eq!(r["status"], "skipped");
    assert_eq!(r["reason"], "no test steps apply to main");
    let zero = json!({"passed":0,"failed":0,"skipped":0,"unreported_steps":0});
    assert_eq!(r["tests"], zero);
    let told = told(&mut two);
    assert_eq!(told[1]["body"]["status"], "skipped");
    assert_eq!(told[2]["body"]["passed"], false);
}

/// What an empty plan makes of the packed `recipe`.
async fn empty_plan_of(recipe: &str) -> Value {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let mut pair = handoff(&two);
    both(&mut pair, |b| {
        b["handoff"]["test_plan"] = json!([]);
        b["steps"][0]["artifacts"] = json!(["artifacts/pack/tests.toml"]);
    });
    save(&two, &pair.0).await;
    take(&h, &t, &pair.1).await;
    let builder = two.p.connect("builder");
    let mut requests = builder.requests("builder").await.unwrap();
    let (cancel, begun) = (Cancel::default(), AtomicBool::new(false));
    let mut held = None;
    let job = t.jobs.run_job(h.clone(), RUN, &cancel, &begun, &mut held);
    let answer = async {
        let d = requests.next().await.unwrap().unwrap();
        let m = d.message.as_ref().unwrap();
        let value = json!({"size":recipe.len(),"mode":0o644,"data":STANDARD.encode(recipe)});
        let reply = Reply::value(value).body(&m.env.id);
        builder.answer(m, reply).await.unwrap();
        d.ack().await.unwrap();
    };
    let (done, ()) = tokio::join!(job, answer);
    if let Err(why) = done {
        t.jobs.finish(h.as_ref(), RUN, &Err(why)).await.unwrap();
    }
    let r = saved(&h).await;
    check_record(&mut two, &r);
    told(&mut two);
    r
}

#[tokio::test(start_paused = true)]
async fn an_empty_plan_needs_a_recipe_of_its_own_unit_that_has_no_step() {
    for good in ["repo='demo'\nunit='cli'\n", "repo='demo'\nstep=[]\n"] {
        let r = empty_plan_of(good).await;
        assert_eq!(r["status"], "skipped", "{good}");
        assert!(r["recipe_rev"].is_u64());
    }
    for bad in [
        "repo='other'\nunit='cli'\n",
        "repo='demo'\nunit='kit'\n",
        "unit='cli'\n",
        "repo='demo'\nstep='unit'\n",
        "repo='demo'\n[step]\nname='unit'\n",
        "repo='demo'\n[[step]]\nname='unit'\nrun='unit'\n",
    ] {
        assert_eq!(empty_plan_of(bad).await["status"], "not-run", "{bad}");
    }
}

/// A peer takes the claim of a lost tester. A queued run goes on. One that was started ends
/// with the rows that it reached, and its steps do not run again.
#[tokio::test(start_paused = true)]
async fn a_started_run_of_a_lost_tester_is_never_run_again() {
    for running in [false, true] {
        let mut two = Two::new();
        let (a, first) = two.tester("test-a", linux(), &[("test-b", linux())]);
        let (b, second) = two.tester("test-b", linux(), &[("test-a", linux())]);
        let mut pair = handoff(&two);
        if running {
            let slow = json!({"name":"slow","status":"planned"});
            both(&mut pair, |b| {
                let plan = b["handoff"]["test_plan"].as_array_mut().unwrap();
                plan.insert(1, slow.clone());
            });
        } else {
            both(&mut pair, |b| b["handoff"]["test_plan"] = json!([]));
        }
        save(&two, &pair.0).await;
        take(&a, &first, &pair.1).await;
        let passed = json!({"name":"unit","status":"pass",
            "tests":{"passed":2,"failed":0,"skipped":0}});
        let night = json!({"name":"nightly","status":"skipped",
            "reason":"requires nightly trigger"});
        if running {
            first.jobs.begin(a.as_ref(), RUN, None).await.unwrap();
            amend(a.as_ref(), RUN, |r| {
                r["steps"] = json!([passed, {"name":"slow","status":"running"}, night]);
                Ok(true)
            })
            .await
            .unwrap();
        }
        two.p.clock.advance(chrono::Duration::seconds(300));
        let name = key(RUN);
        let rescue = second.jobs.rescue_one(b.as_ref(), &name);
        rescue.await.unwrap();
        let moved = saved(&b).await;
        assert_eq!(moved["host"], "test-b");
        assert_eq!(moved["status"], "queued");
        check_record(&mut two, &moved);

        let worker = second.jobs.for_run(&moved);
        let (cancel, begun) = (Cancel::default(), AtomicBool::new(false));
        let done = worker
            .run_job(b.clone(), RUN, &cancel, &begun, &mut None)
            .await;
        assert_eq!(begun.load(Ordering::Relaxed), !running);
        if let Err(why) = done {
            worker.finish(b.as_ref(), RUN, &Err(why)).await.unwrap();
        }
        let r = saved(&b).await;
        check_record(&mut two, &r);
        let told = told(&mut two);
        if !running {
            assert_eq!(r["status"], "skipped");
            continue;
        }
        assert_eq!(r["status"], "not-run");
        assert_eq!(r["not_run_cause"], "ended");
        assert_eq!((&r["steps"][0], &r["steps"][2]), (&passed, &night));
        assert_eq!(r["steps"][1]["status"], "stopped");
        assert!(r["steps"][1]["reason"].is_string());
        let last = told.last().unwrap();
        assert_eq!(last["env"]["kind"], "evt.tester.not_run");
        assert_eq!(last["body"]["steps"], r["steps"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_saved_verdict_that_contradicts_its_plan_is_not_published() {
    let skip = |name: &str, why: &str| json!({"name":name,"status":"skipped","reason":why});
    let night = || skip("nightly", "requires nightly trigger");
    for (status, empty, steps) in [
        ("skipped", false, json!([skip("unit", "left out"), night()])),
        ("pass", true, json!([])),
        ("fail", true, json!([])),
    ] {
        let mut two = Two::new();
        let (h, t) = two.tester("test-a", linux(), &[]);
        let mut pair = handoff(&two);
        if empty {
            both(&mut pair, |b| b["handoff"]["test_plan"] = json!([]));
        }
        save(&two, &pair.0).await;
        take(&h, &t, &pair.1).await;
        amend(h.as_ref(), RUN, |r| {
            r["status"] = status.into();
            r["steps"] = steps.clone();
            r["reason"] = "saved".into();
            r["recipe_rev"] = 3.into();
            r["tests"] = json!({"passed":0,"failed":0,"skipped":0,"unreported_steps":0});
            Ok(true)
        })
        .await
        .unwrap();
        assert!(crate::asker::of(&saved(&h).await).is_err(), "{status}");
        t.jobs.recover(h.as_ref(), RUN).await.unwrap();
        let r = saved(&h).await;
        check_record(&mut two, &r);
        assert_eq!(r["status"], "not-run", "{status}");
        assert_eq!(kinds(&told(&mut two)), ["evt.tester.not_run"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_platform_without_a_tester_gets_one_notice() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", mac(), &[]);
    let (build, event) = handoff(&two);
    save(&two, &build).await;
    take(&h, &t, &event).await;
    let (cancel, begun) = (Cancel::default(), AtomicBool::new(false));
    let mut held = None;
    let job = t.jobs.run_job(h.clone(), RUN, &cancel, &begun, &mut held);
    let why = job.await.unwrap_err();
    t.jobs.finish(h.as_ref(), RUN, &Err(why)).await.unwrap();
    let r = saved(&h).await;
    check_record(&mut two, &r);
    assert_eq!(r["not_run_cause"], "no-tester");
    assert_eq!(kinds(&told(&mut two)), ["evt.tester.not_run"]);
}

#[tokio::test(start_paused = true)]
async fn a_run_that_is_cut_off_keeps_its_rows_with_reasons() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let (build, event) = handoff(&two);
    save(&two, &build).await;
    take(&h, &t, &event).await;
    t.jobs.begin(h.as_ref(), RUN, None).await.unwrap();
    amend(h.as_ref(), RUN, |r| {
        r["steps"] = json!([{"name":"unit","status":"running"}]);
        Ok(true)
    })
    .await
    .unwrap();
    t.jobs.recover(h.as_ref(), RUN).await.unwrap();
    let r = saved(&h).await;
    check_record(&mut two, &r);
    assert_eq!(r["status"], "not-run");
    assert_eq!(r["steps"][0]["status"], "stopped");
    told(&mut two);
}

#[tokio::test(start_paused = true)]
async fn no_request_repeats_or_replaces_a_main_run() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let (build, event) = handoff(&two);
    save(&two, &build).await;
    take(&h, &t, &event).await;
    let steps = vec![
        step("unit", StepStatus::Fail, Some((0, 1, 0))),
        step("nightly", StepStatus::Skipped, None),
    ];
    end(&h, &t, BuildStatus::Fail, steps).await;
    let r = saved(&h).await;
    assert!(way_out(&r).is_none());
    let e = t.jobs.check_repeat(h.as_ref(), &r).await.unwrap_err();
    assert_eq!(e.to_string(), plan::fixed::ONCE);
    let (m, ov) = overriding(&two, "fresh", RUN);
    let e = t.jobs.way(h.clone(), &m, &ov).await.unwrap_err();
    assert_eq!(e.to_string(), plan::fixed::ONCE);
    assert_eq!(records(h.as_ref()).await.unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_record_with_another_plan_than_its_handoff_is_refused() {
    let two = Two::new();
    let good = two.example("doc.tester.run.v3", "passed.json");
    crate::asker::of(&good).unwrap();
    let dir = two.e.roots()[0].join("tester/doc.tester.run.v3.examples/reader-bad");
    let text = std::fs::read_to_string(dir.join("handoff-plan-mismatch.json")).unwrap();
    assert!(crate::asker::of(&serde_json::from_str(&text).unwrap()).is_err());
}

#[test]
fn a_result_too_large_for_the_hub_keeps_what_a_verdict_needs_of_each_row() {
    let two = Two::new();
    let mut r = two.example("doc.tester.run.v3", "passed.json");
    r["steps"][0]["log"] = "x".repeat(RUN_LIMIT).into();
    fit_result(&mut r).unwrap();
    crate::asker::of(&r).unwrap();
    assert_eq!(r["steps"][0]["tests"]["passed"], 1);
    r["steps"][0]["tests"]["more"] = "x".repeat(RUN_LIMIT).into();
    fit_result(&mut r).unwrap();
    assert_eq!(r["status"], "not-run");
    assert!(r.get("tests").is_none());
}
