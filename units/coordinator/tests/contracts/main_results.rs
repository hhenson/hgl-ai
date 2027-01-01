//! What the coordinator tells of the full runs of a fixed main (#7984).
use super::*;

struct Rig {
    p: Player,
    ctx: Ctx,
    d: Dispatch,
}

/// A commit of main.
fn sha(n: u8) -> String {
    format!("{n:02x}").repeat(20)
}

fn given(path: &str, head: u8) -> Message {
    let bytes = serde_json::to_vec(&example(&format!("{path}.json"))).unwrap();
    let mut m = Message::decode(&bytes, Place::new("EVT", 0)).unwrap();
    m.body["head"] = json!(sha(head));
    m.body["main_head"] = json!(sha(head));
    m.body["checkout_sha"] = json!(sha(head));
    m
}

fn built(head: u8, pass: bool) -> Message {
    let name = if pass { "main" } else { "failed-step" };
    given(
        &format!("builder/evt.builder.built.v5.examples/ok/{name}"),
        head,
    )
}

/// The step `unit` failed with `count` failed tests, of which these are named.
fn failed(head: u8, count: u64, tests: &[&str]) -> Message {
    let mut m = given("tester/evt.tester.verdict.v3.examples/ok/failed-test", head);
    m.body["steps"][0]["tests"]["failed"] = json!(count);
    m.body["tests"]["failed"] = json!(count);
    let failures = tests.iter().map(
        |name| json!({"step":"unit","name":name,"message":"assertion failed","start":0,"end":1}),
    );
    m.body["tests"]["failures"] = failures.collect();
    m
}

fn passed(head: u8) -> Message {
    given("tester/evt.tester.verdict.v3.examples/ok/main", head)
}

impl Rig {
    async fn new() -> Self {
        let (p, _, ctx, _) = setup().await;
        let d = dispatch();
        Self { p, ctx, d }
    }

    /// Give it as a new event, and then once more.
    async fn play(&self, mut m: Message) -> Message {
        m.env.id = format!("main-result-{}", self.p.hub.stored().len());
        inject(&self.p, &mut m);
        for _ in 0..2 {
            assert_eq!(self.d.handle(&self.ctx, &m).await, Handled::Done);
        }
        m
    }

    async fn lands(&self, head: u8) {
        let mut m = given("lander/evt.lander.landed.v1.examples/ok/by-rules", head);
        m.env.about.as_mut().unwrap().repo = Some("demo".into());
        m.body["merge"]["merge_commit"] = json!(sha(head));
        m.body["merge"]["resulting_main"] = json!(sha(head));
        self.play(m).await;
    }

    fn told(&self) -> Vec<String> {
        let all = self.p.hub.stored().into_iter().map(|s| s.decode().unwrap());
        all.filter(|m| m.body["rule"] == "main-failure")
            .map(|m| {
                assert_eq!(m.env.kind, "evt.coordinator.decision");
                assert_eq!(m.body["action"], "escalate");
                assert_eq!(m.body["state"], "applied");
                m.body["reason"].as_str().unwrap().to_owned()
            })
            .collect()
    }
}

#[tokio::test]
async fn a_build_failure_is_told_once_until_the_step_passes_again() {
    let r = Rig::new().await;
    r.play(built(1, true)).await;
    assert!(r.told().is_empty());
    r.play(built(2, false)).await;
    r.play(built(3, false)).await;
    let place = "of demo, build of cli on linux-x86_64";
    let passed = format!("step compile fails, last main that passed it: {}", sha(1));
    assert_eq!(r.told(), [format!("main {} {place}: {passed}", sha(2))]);

    r.play(built(4, true)).await;
    r.play(built(5, false)).await;
    assert_eq!(r.told().len(), 2);
    assert!(r.told()[1].contains(&sha(5)) && r.told()[1].ends_with(&sha(4)));
}

#[tokio::test]
async fn each_test_has_its_own_last_main_and_only_a_new_failure_is_told() {
    let r = Rig::new().await;
    r.play(passed(1)).await;
    r.play(failed(2, 1, &["a"])).await;
    r.play(failed(3, 1, &["a"])).await;
    let place = "of demo, tests of cli on linux-x86_64";
    let first = format!(
        "main {} {place}: step unit fails, last main that passed it: {}; failed: a; \
         last main without these failures: {}",
        sha(2),
        sha(1),
        sha(1)
    );
    assert_eq!(r.told(), [first]);

    r.play(failed(4, 2, &["a", "b"])).await;
    let second = format!(
        "main {} {place}: step unit fails in more tests; failed: b; \
         last main without these failures: {}",
        sha(4),
        sha(3)
    );
    assert_eq!(r.told()[1..], [second]);

    // `a` passes for one main while the step goes on failing.
    r.play(failed(5, 1, &["b"])).await;
    assert_eq!(r.told().len(), 2);
    r.play(failed(6, 2, &["a", "b"])).await;
    assert!(r.told()[2].contains("failed: a;") && r.told()[2].ends_with(&sha(5)));
}

#[tokio::test]
async fn a_list_that_lacks_failed_tests_proves_nothing_of_the_others() {
    let r = Rig::new().await;
    r.play(passed(1)).await;
    r.play(failed(2, 3, &["a"])).await;
    // `b` can have failed on main 2 as well.
    r.play(failed(3, 2, &["a", "b"])).await;
    assert_eq!(r.told().len(), 1);
    r.play(failed(4, 3, &["a", "b", "c"])).await;
    assert!(r.told()[1].contains("failed: c;") && r.told()[1].ends_with(&sha(3)));
}

#[tokio::test]
async fn a_failure_with_no_failed_step_is_told_too() {
    let r = Rig::new().await;
    let fails = |head| {
        let mut m = built(head, false);
        m.body["steps"] = json!([{"name":"compile","status":"pass"}]);
        m
    };
    r.play(fails(1)).await;
    r.play(fails(2)).await;
    let [told] = &r.told()[..] else {
        panic!("{:?}", r.told())
    };
    assert!(told.ends_with("the build fails, last main that passed it: none on record"));
}

#[tokio::test]
async fn platforms_units_and_repositories_are_apart() {
    let r = Rig::new().await;
    r.play(built(1, false)).await;
    for (field, value) in [("arch", "aarch64"), ("unit", "deploy"), ("repo", "other")] {
        let mut m = built(1, false);
        m.body[field] = json!(value);
        r.play(m).await;
    }
    assert_eq!(r.told().len(), 4);
    assert!(r.told()[1].contains("cli on linux-arm64"));
    assert!(r.told()[3].contains("of other, build"));
}

#[tokio::test]
async fn work_that_did_not_run_neither_begins_nor_ends_a_failure() {
    let r = Rig::new().await;
    let unrun = |head| {
        let mut m = given("builder/evt.builder.not_run.v2.examples/ok/main", head);
        m.body["arch"] = json!("x86_64");
        m
    };
    r.play(unrun(1)).await;
    assert!(r.told().is_empty());
    r.play(built(2, false)).await;
    r.play(unrun(3)).await;
    r.play(given("tester/evt.tester.not_run.v2.examples/ok/main", 3))
        .await;
    r.play(built(4, false)).await;
    assert_eq!(r.told().len(), 1);
}

#[tokio::test]
async fn an_earlier_main_that_is_tested_later_changes_nothing() {
    let r = Rig::new().await;
    r.play(built(1, true)).await;
    for head in [2, 3, 4] {
        r.lands(head).await;
    }
    r.play(built(3, false)).await;
    assert_eq!(r.told().len(), 1);
    // Neither a landing that is known nor one from before the first run ends it.
    r.play(built(2, true)).await;
    r.play(built(9, true)).await;
    r.play(built(4, false)).await;
    assert_eq!(r.told().len(), 1);
    // The same main can be tested again.
    r.play(built(4, true)).await;
    r.play(built(4, false)).await;
    assert_eq!(r.told().len(), 2);
}

#[tokio::test]
async fn a_failure_is_told_after_a_stop_before_or_after_its_record() {
    let record = "doc.coordinator.main-results.demo.cli.linux-x86_5f64";
    // The last stop is after the message and before its record is cleared.
    for (point, after) in [(record, 0), ("evt.coordinator.decision", 0), (record, 1)] {
        let r = Rig::new().await;
        r.p.hub.cut(point, after);
        let mut m = built(1, false);
        inject(&r.p, &mut m);
        let cut = r.d.handle(&r.ctx, &m).await;
        assert!(matches!(cut, Handled::Stuck(_)), "{point} {cut:?}");
        assert_eq!(r.told().len(), after);
        // A coordinator that has just started.
        let done = dispatch().handle(&r.ctx, &m).await;
        assert_eq!(done, Handled::Done);
        r.play(built(2, false)).await;
        assert_eq!(r.told().len(), 1, "{point}");
    }
}

#[tokio::test]
async fn a_long_list_of_tests_is_counted_and_keeps_the_commits() {
    let r = Rig::new().await;
    r.play(passed(1)).await;
    let names: Vec<_> = (0..200).map(|n| format!("suite::case_{n:03}")).collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    r.play(failed(2, 200, &names)).await;
    let [told] = &r.told()[..] else {
        panic!("{:?}", r.told())
    };
    assert!(told.len() <= 1024 && told.contains("suite::case_000") && told.contains(" more; "));
    assert!(told.contains(&sha(2)) && told.ends_with(&sha(1)));
}

#[tokio::test]
async fn a_result_of_a_task_or_of_another_sender_is_refused() {
    let r = Rig::new().await;
    let mut of_task = built(1, false);
    of_task.env.about = serde_json::from_value(json!({"repo":"demo","issue":7})).unwrap();
    let mut elsewhere = built(1, false);
    elsewhere.env.about = serde_json::from_value(json!({"repo":"other"})).unwrap();
    let mut foreign = built(1, false);
    foreign.env.sender = "tester.build-a".into();
    let mut running = built(1, false);
    running.body["steps"][0]["status"] = json!("running");
    for (n, mut m) in [of_task, elsewhere, foreign, running]
        .into_iter()
        .enumerate()
    {
        m.env.id = format!("wrong-{n}");
        inject(&r.p, &mut m);
        let done = r.d.handle(&r.ctx, &m).await;
        assert!(matches!(done, Handled::Refused(_)), "{n} {done:?}");
    }
    assert!(r.told().is_empty());
}

#[tokio::test]
async fn a_build_of_another_purpose_is_passed_over() {
    let r = Rig::new().await;
    let mut m = built(1, false);
    m.env.v = 4;
    m.body["purpose"] = json!("ready");
    r.play(m).await;
    assert!(r.told().is_empty());
}
