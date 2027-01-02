//! What the coordinator tells of the full runs of a fixed main (#7984).
use super::*;

const LINE: &str = "line-1";

struct Rig {
    p: Player,
    ctx: Ctx,
    d: Dispatch,
}

/// A commit of main.
fn sha(n: u8) -> String {
    format!("{n:02x}").repeat(20)
}

/// On one line of main, where each commit is newer than those of a lower number.
fn on(mut m: Message, line: &str, head: u8, tip: u8) -> Message {
    m.body["main_head"] = json!(sha(tip));
    m.body["main_place"] =
        json!({"line":line,"head":u64::from(head) + 1,"main_head":u64::from(tip) + 1});
    m
}

fn unplaced(mut m: Message) -> Message {
    m.body.as_object_mut().unwrap().remove("main_place");
    m
}

/// A test run has `main_head` and `main_place` as its build's, and `Rig::give` puts them
/// into that record.
fn given(path: &str, head: u8) -> Message {
    let bytes = serde_json::to_vec(&example(&format!("{path}.json"))).unwrap();
    let mut m = Message::decode(&bytes, Place::new("EVT", 0)).unwrap();
    m.body["head"] = json!(sha(head));
    m.body["checkout_sha"] = json!(sha(head));
    on(m, LINE, head, head)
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

    async fn write(&self, key: &str, value: Value) {
        let h = self.p.connect("builder.build-a");
        match h.doc_get(key).await.unwrap() {
            Some(doc) => h.doc_update(key, value, doc.revision).await.unwrap(),
            None => h.doc_create(key, value).await.unwrap(),
        };
    }

    /// Give it to the hub, with the record of its build if it is of a test run.
    async fn give(&self, m: &mut Message) {
        if m.env.kind == "evt.tester.verdict" {
            let mut build = example("builder/doc.builder.build.v5.examples/ok/passed.json");
            for field in ["repo", "head", "tree", "unit", "platform", "arch", "ask"] {
                build[field] = m.body[field].clone();
            }
            build["id"] = m.body["build"].clone();
            build["checkout_sha"] = m.body["head"].clone();
            let body = m.body.as_object_mut().unwrap();
            for field in ["main_head", "main_place"] {
                if let Some(value) = body.remove(field) {
                    build[field] = value;
                }
            }
            let key = format!("doc.builder.build.{}", build["id"].as_str().unwrap());
            self.write(&key, build).await;
        }
        inject(&self.p, m);
    }

    /// Give it as a new event, and then once more.
    async fn play(&self, mut m: Message) -> Message {
        m.env.id = format!("main-result-{}", self.p.hub.stored().len());
        self.give(&mut m).await;
        for _ in 0..2 {
            assert_eq!(self.d.handle(&self.ctx, &m).await, Handled::Done);
        }
        m
    }

    /// Main stands on this line now.
    async fn stands_on(&self, line: &str) {
        let doc = json!({"repo":"demo","line":line,"tip":sha(9),"place":10});
        self.write("doc.builder.main-line.demo", doc).await;
    }

    async fn rules(&self, edit: impl FnOnce(&mut Value)) {
        revise(&self.p, "rules", "doc.rules.rules", edit).await;
    }

    /// Whether the rules name a controller.
    async fn controlled(&self, yes: bool) {
        self.rules(|r| {
            let seats = r["seat"].as_array_mut().unwrap();
            let (from, to) = if yes {
                ("nobody", "controller")
            } else {
                ("controller", "nobody")
            };
            let seat = seats.iter_mut().find(|s| s["role"] == from).unwrap();
            seat["role"] = json!(to);
        })
        .await;
    }

    async fn rules_changed(&self) {
        let doc = self.ctx.hub.doc_get("doc.rules.rules").await.unwrap();
        let mut m = start_labels::rules_changed(doc.unwrap().revision.0);
        inject(&self.p, &mut m);
        assert_eq!(self.d.handle(&self.ctx, &m).await, Handled::Done);
    }

    fn sent(&self, kind: &str) -> Vec<Message> {
        let all = self.p.hub.stored().into_iter().map(|s| s.decode().unwrap());
        all.filter(|m| m.env.kind == kind).collect()
    }

    /// The texts of the notes. Each has its own decision, which went out before it.
    fn told(&self) -> Vec<String> {
        let mut decisions = self.sent("evt.coordinator.decision");
        decisions.retain(|m| m.body["rule"] == "main-failure");
        let notes = self.sent("note.main-failure");
        assert_eq!(decisions.len(), notes.len());
        let pairs = decisions.iter().zip(&notes);
        pairs
            .map(|(decision, note)| {
                assert_eq!(decision.body["action"], "alert");
                assert_eq!(note.env.id, format!("note-{}", decision.env.id));
                let about = note.env.about.as_ref().unwrap();
                assert_eq!(about.step.as_ref(), Some(&decision.env.id));
                assert_eq!(note.body["text"], decision.body["reason"]);
                note.body["text"].as_str().unwrap().to_owned()
            })
            .collect()
    }
}

/// The step `unit` ran `names` and maybe others, and `skipped` were left out.
fn counted(mut m: Message, skipped: u64, names: &[&str]) -> Message {
    let tests = &mut m.body["steps"][0]["tests"];
    let failed = tests["failed"].as_u64().unwrap_or(0);
    *tests = json!({"passed":names.len(),"failed":failed,"skipped":skipped,
        "cases":{"names":names,"omitted":failed}});
    m
}

const OF_TESTS: &str = "unit cli, linux-x86_64, test run 20261231-193000-bb0002.";

fn title(head: u8, of: &str) -> String {
    format!("[coord] Main failed: demo at {}, {of}\n", sha(head))
}

fn last(head: u8) -> String {
    format!("Last known pass on {}.\n", sha(head))
}

/// The decision and the note of the contract's examples, from the outcomes that they name.
#[tokio::test]
async fn the_examples_of_the_contract_are_what_goes_out() {
    let mut r = Rig::new().await;
    let set = |mut m: Message, head: &str, fields: Value| {
        for field in ["head", "main_head", "checkout_sha"] {
            m.body[field] = json!(head);
        }
        let place = u64::from_str_radix(&head[..2], 16).unwrap() + 1;
        m.body["main_place"] = json!({"line":LINE,"head":place,"main_head":place});
        for (field, value) in fields.as_object().unwrap() {
            m.body[field] = value.clone();
        }
        m
    };
    let zero = |end: char| format!("{}{end}", "0".repeat(39));
    let (one, two) = ("1".repeat(40), "2".repeat(40));
    let mac = json!({"platform":"macos","arch":"aarch64","id":"20261231-195000-aa0012"});
    let (input, line, tabs) = ("parse::empty_input", "parse::long_line", "parse::tabs");
    // Of the tests, only `empty_input` is known to have passed on the first main.
    let first = counted(passed(0), 1, &[input]);
    let second = counted(failed(0, 2, &[input, line]), 0, &[tabs]);
    let third = failed(0, 1, &[tabs]);
    let play = [
        ("first", set(first, &zero('a'), json!({}))),
        ("first-build", set(built(0, true), &zero('b'), mac.clone())),
        (
            "demo-main-linux-tests-01",
            set(second, &one, json!({"id":"20261231-200000-bb0011"})),
        ),
        ("demo-main-macos-build-01", set(built(0, false), &one, mac)),
        (
            "demo-main-linux-tests-02",
            set(third, &two, json!({"id":"20261231-210000-bb0013"})),
        ),
    ];
    for (id, mut m) in play {
        m.env.id = id.into();
        r.give(&mut m).await;
        assert_eq!(r.d.handle(&r.ctx, &m).await, Handled::Done, "{id}");
    }
    assert_eq!(r.told().len(), 3);
    for (n, name) in ["tests", "build", "test-in-failing-step"]
        .iter()
        .enumerate()
    {
        for (kind, path) in [
            (
                "evt.coordinator.decision",
                format!("coordinator/evt.coordinator.decision.v2.examples/ok/main-failure-{name}"),
            ),
            (
                "note.main-failure",
                format!("roles/note.main-failure.v1.examples/ok/{name}"),
            ),
        ] {
            let mut wanted = example(&format!("{path}.json"));
            let sent = &r.sent(kind)[n];
            let mut sent: Value = serde_json::from_slice(&sent.encode()).unwrap();
            for v in [&mut wanted, &mut sent] {
                v["env"].as_object_mut().unwrap().remove("time");
                v["body"].as_object_mut().unwrap().remove("trigger");
            }
            assert_eq!(sent, wanted, "{path}");
        }
    }
    assert_eq!(r.p.check_published(&UNIT), Vec::<String>::new());
}

#[tokio::test]
async fn a_build_failure_is_told_once_until_the_step_passes_again() {
    let r = Rig::new().await;
    r.play(built(1, true)).await;
    assert!(r.told().is_empty());
    r.play(built(2, false)).await;
    r.play(built(3, false)).await;
    let first = format!("- Step compile. {}", last(1));
    assert_eq!(r.told().len(), 1);
    assert!(r.told()[0].contains(&sha(2)) && r.told()[0].ends_with(&first));

    r.play(built(4, true)).await;
    r.play(built(5, false)).await;
    assert_eq!(r.told().len(), 2);
    assert!(r.told()[1].contains(&sha(5)) && r.told()[1].ends_with(&last(4)));
}

#[tokio::test]
async fn only_a_new_failure_in_a_failing_step_is_told() {
    let r = Rig::new().await;
    r.play(passed(1)).await;
    r.play(counted(passed(1), 0, &[])).await;
    r.play(failed(2, 1, &["a"])).await;
    r.play(failed(3, 1, &["a"])).await;
    let first = format!(
        "{}- Step unit. {}  - Test a. {}",
        title(2, OF_TESTS),
        last(1),
        last(1)
    );
    assert_eq!(r.told(), [first]);

    r.play(failed(4, 2, &["a", "b"])).await;
    let second = format!(
        "{}- Step unit. Failing since {}. {}  - Test b. {}",
        title(4, OF_TESTS),
        sha(2),
        last(1),
        last(1)
    );
    assert_eq!(r.told()[1..], [second]);

    // `a` is not named on main 5, which proves nothing. On main 6 it is known to pass.
    r.play(failed(5, 1, &["b"])).await;
    r.play(failed(5, 2, &["a", "b"])).await;
    assert_eq!(r.told().len(), 2);
    r.play(counted(failed(6, 1, &["b"]), 0, &["a"])).await;
    r.play(failed(7, 2, &["a", "b"])).await;
    assert!(r.told()[2].ends_with(&format!("  - Test a. {}", last(6))));
    assert!(!r.told()[2].contains("Test b"));
}

#[tokio::test]
async fn a_test_that_may_have_been_skipped_stays_unknown() {
    let r = Rig::new().await;
    r.play(counted(passed(1), 0, &[])).await;
    r.play(failed(2, 1, &["a"])).await;
    r.play(counted(passed(3), 1, &["b"])).await;
    r.play(failed(4, 1, &["a"])).await;
    let second = format!(
        "{}- Step unit. {}  - Test a. {}",
        title(4, OF_TESTS),
        last(3),
        last(1)
    );
    assert_eq!(r.told()[1..], [second]);
    // Once all passed, `a` did.
    r.play(counted(passed(5), 0, &[])).await;
    r.play(failed(6, 1, &["a"])).await;
    assert!(r.told()[2].ends_with(&format!("  - Test a. {}", last(5))));
}

#[tokio::test]
async fn fewer_names_than_failures_prove_no_pass() {
    let r = Rig::new().await;
    r.play(failed(1, 1, &["a"])).await;
    r.play(counted(failed(2, 2, &["b"]), 0, &["a"])).await;
    r.play(failed(3, 1, &["a"])).await;
    assert_eq!(r.told().len(), 2);
    assert!(r.told()[1].contains("Test b. No earlier pass known."));
}

#[tokio::test]
async fn a_failure_under_the_name_of_the_step_is_no_test() {
    let r = Rig::new().await;
    r.play(failed(1, 1, &["a"])).await;
    r.play(failed(2, 0, &["unit"])).await;
    assert_eq!(r.told().len(), 1);
    r.play(passed(3)).await;
    r.play(failed(4, 0, &["unit"])).await;
    let second = format!("{}- Step unit. {}", title(4, OF_TESTS), last(3));
    assert_eq!(r.told()[1..], [second]);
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
    assert!(r.told()[1].contains("unit cli, linux-arm64, build "));
    assert!(r.told()[3].contains("failed: other at "));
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
    type Outcome = fn(u8) -> Message;
    let builds: [Outcome; 2] = [|head| built(head, true), |head| built(head, false)];
    let tests: [Outcome; 2] = [passed, |head| failed(head, 0, &[])];
    for [pass, fail] in [builds, tests] {
        let r = Rig::new().await;
        // Its place tells the order, with no landing and whatever main has become since.
        r.play(on(fail(3), LINE, 3, 7)).await;
        assert_eq!(r.told().len(), 1);
        r.play(on(pass(2), LINE, 2, 8)).await;
        r.play(fail(4)).await;
        assert_eq!(r.told().len(), 1);
        // The same main can be tested again.
        r.play(pass(4)).await;
        r.play(fail(3)).await;
        assert_eq!(r.told().len(), 1);
        r.play(fail(4)).await;
        assert_eq!(r.told().len(), 2);
    }
}

#[tokio::test]
async fn the_tests_of_a_main_count_after_the_build_of_a_newer_one() {
    let r = Rig::new().await;
    r.play(built(2, false)).await;
    r.play(failed(1, 1, &["a"])).await;
    assert_eq!(r.told().len(), 2);
    assert!(r.told()[1].starts_with(&title(1, OF_TESTS)));
}

/// A main of unknown order is told when it fails, and its pass proves nothing.
async fn is_unknown(r: &Rig, change: &dyn Fn(Message) -> Message, name: &str) {
    let before = r.told().len();
    r.play(built(3, false)).await;
    r.play(change(built(5, true))).await;
    r.play(built(3, false)).await;
    assert_eq!(r.told().len(), before + 1, "{name}");
    r.play(built(3, true)).await;
    for _ in 0..2 {
        r.play(change(built(5, false))).await;
        assert_eq!(r.told().len(), before + 2, "{name}");
    }
    let last = r.told().pop().unwrap();
    assert!(
        last.contains("not known whether this main is older"),
        "{last}"
    );
    assert!(last.contains(&sha(5)), "{last}");
    r.play(built(3, true)).await;
}

#[tokio::test]
async fn an_unknown_order_is_not_settled_by_arrival() {
    let r = Rig::new().await;
    is_unknown(&r, &unplaced, "no place").await;
    is_unknown(&r, &|m| on(m, "line-2", 5, 5), "another line").await;
    let places = |head: Option<u64>, tip: u64, main: u8| {
        move |mut m: Message| {
            m.body["main_head"] = json!(sha(main));
            m.body["main_place"] = json!({"line":LINE,"main_head":tip});
            if let Some(head) = head {
                m.body["main_place"]["head"] = json!(head);
            }
            m
        }
    };
    for (name, head, tip, main) in [
        ("a head above the tip", Some(9), 8, 7),
        ("one place for head and tip", Some(8), 8, 7),
        ("two places for the tip", Some(6), 8, 5),
        ("a tip without its place as head", None, 6, 5),
        ("the place of another commit", Some(4), 8, 7),
        ("another place of a known commit", Some(6), 7, 3),
        ("a side parent of a newer main", None, 8, 7),
    ] {
        is_unknown(&r, &places(head, tip, main), name).await;
    }
}

#[tokio::test]
async fn a_side_parent_is_older_than_the_main_that_has_it() {
    let side = |mut m: Message, tip: u8| {
        m.body["main_head"] = json!(sha(tip));
        m.body["main_place"] = json!({"line":LINE,"main_head":u64::from(tip) + 1});
        m
    };
    let r = Rig::new().await;
    r.play(built(3, false)).await;
    r.play(side(built(5, true), 3)).await;
    r.play(built(4, false)).await;
    assert_eq!(r.told().len(), 1);

    let r = Rig::new().await;
    r.play(side(built(5, false), 3)).await;
    r.play(built(2, true)).await;
    r.play(built(3, true)).await;
    r.play(built(4, false)).await;
    assert_eq!(r.told().len(), 2);
    assert!(r.told()[1].ends_with(&last(3)));
}

#[tokio::test]
async fn judging_goes_over_to_the_line_on_which_main_stands() {
    let r = Rig::new().await;
    r.stands_on(LINE).await;
    r.play(built(7, false)).await;
    // Main was forced back, so its places are lower now.
    r.stands_on("line-2").await;
    r.play(on(built(2, true), "line-2", 2, 2)).await;
    r.play(on(built(3, false), "line-2", 3, 3)).await;
    assert_eq!(r.told().len(), 2);
    assert!(r.told()[1].ends_with(&last(2)));
    // One of the line before does not take it back.
    r.play(built(8, true)).await;
    r.play(on(built(4, false), "line-2", 4, 4)).await;
    assert_eq!(r.told().len(), 2);
}

#[tokio::test]
async fn a_test_run_without_the_record_of_its_build_has_no_place() {
    for field in [None, Some("repo"), Some("head"), Some("arch")] {
        let r = Rig::new().await;
        r.play(failed(1, 1, &["a"])).await;
        let mut m = passed(2);
        m.env.id = "of-a-lost-build".into();
        r.give(&mut m).await;
        let key = format!("doc.builder.build.{}", m.body["build"].as_str().unwrap());
        let mut build = r.ctx.hub.doc_get(&key).await.unwrap().unwrap().value;
        match field {
            Some(field) => build[field] = failed(3, 0, &[]).body["id"].clone(),
            None => build = json!({}),
        }
        r.write(&key, build).await;
        assert_eq!(r.d.handle(&r.ctx, &m).await, Handled::Done);
        r.play(failed(3, 1, &["a"])).await;
        assert_eq!(r.told().len(), 1, "{field:?}");
    }
}

#[tokio::test]
async fn an_outcome_counts_once_by_its_id() {
    let r = Rig::new().await;
    let mut first = r.play(built(1, false)).await;
    r.play(built(2, true)).await;
    inject(&r.p, &mut first);
    assert_eq!(r.d.handle(&r.ctx, &first).await, Handled::Done);
    r.play(built(3, true)).await;
    assert_eq!(r.told().len(), 1);
}

#[tokio::test]
async fn a_failure_is_told_once_after_a_stop_at_any_step() {
    let record = "doc.coordinator.main-results.demo.cli.linux-x86_5f64";
    let (decision, note) = ("evt.coordinator.decision", "note.control.controller");
    // The record is written with both pending, then once for each that is confirmed.
    for (point, after) in [
        (record, 0),
        (decision, 0),
        (record, 1),
        (note, 0),
        (record, 2),
    ] {
        let r = Rig::new().await;
        r.p.hub.cut(point, after);
        let mut m = built(1, false);
        inject(&r.p, &mut m);
        let cut = r.d.handle(&r.ctx, &m).await;
        assert!(matches!(cut, Handled::Stuck(_)), "{point} {after} {cut:?}");
        // A coordinator that has just started.
        let done = dispatch().handle(&r.ctx, &m).await;
        assert_eq!(done, Handled::Done);
        r.play(built(2, false)).await;
        assert_eq!(r.told().len(), 1, "{point} {after}");
        for subject in [decision, note] {
            let calls = r.p.hub.sent_calls();
            let calls = calls.iter().filter(|(to, _)| *to == subject).count();
            assert_eq!(calls, 1, "{point} {after} {subject}");
        }
    }
}

#[tokio::test]
async fn what_still_fails_is_told_once_the_rules_name_a_controller() {
    let r = Rig::new().await;
    r.controlled(false).await;
    r.play(built(1, false)).await;
    r.play(built(2, true)).await;
    r.play(built(3, false)).await;
    r.play(failed(3, 1, &["a"])).await;
    r.play(failed(4, 2, &["a", "b"])).await;
    r.rules_changed().await;
    assert!(r.told().is_empty());
    r.controlled(true).await;
    for _ in 0..2 {
        r.rules_changed().await;
        let told = r.told();
        // The failure on main 1 is over.
        assert_eq!(told.len(), 3, "{told:?}");
        assert!(told[0].contains(&sha(3)) && told[0].contains("Step compile"));
        assert!(told[1].contains("Test a") && !told[1].contains("Test b"));
        assert!(told[2].contains("Test b") && !told[2].contains("Test a"));
    }
}

#[tokio::test]
async fn a_test_that_passed_before_there_was_a_controller_is_not_told() {
    let r = Rig::new().await;
    r.controlled(false).await;
    r.play(failed(1, 2, &["a", "b"])).await;
    r.play(counted(failed(2, 1, &["b"]), 0, &["a"])).await;
    r.play(failed(3, 2, &["a", "b"])).await;
    r.controlled(true).await;
    r.rules_changed().await;
    let told = r.told();
    // The failure of `a` on main 1 is over. That on main 3 is another.
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[0].contains("Test b") && !told[0].contains("Test a"));
    assert!(told[1].starts_with(&title(3, OF_TESTS)));
    assert!(told[1].contains(&format!("Test a. {}", last(2))) && !told[1].contains("Test b"));
}

/// The step `name` failed too, in these tests.
fn and_step(mut m: Message, name: &str, tests: &[&str]) -> Message {
    let mut step = m.body["steps"][0].clone();
    step["name"] = json!(name);
    step["tests"]["failed"] = json!(tests.len());
    m.body["steps"].as_array_mut().unwrap().push(step);
    for test in tests {
        let failure =
            json!({"step":name,"name":test,"message":"assertion failed","start":0,"end":1});
        m.body["tests"]["failures"]
            .as_array_mut()
            .unwrap()
            .push(failure);
    }
    m
}

#[tokio::test]
async fn a_cut_keeps_the_order_and_leaves_no_failing_step_without_its_new_test() {
    // The long names fill the text but for some room, which differs each time.
    for spare in (0..180).step_by(15) {
        let r = Rig::new().await;
        r.play(and_step(failed(1, 0, &[]), "later", &[])).await;
        let mut names: Vec<_> = (0..7).map(|n| format!("{n}{}", "x".repeat(999))).collect();
        names.push(format!("7{}", "x".repeat(470 + spare)));
        names.push(format!("8{}", "y".repeat(900)));
        names.push("9".into());
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        let m = failed(2, names.len() as u64, &names);
        r.play(and_step(m, "later", &["new"])).await;
        let told = r.told().pop().unwrap();
        assert!(told.chars().count() <= 8192);
        let lines: Vec<_> = told.lines().collect();
        // What comes after the first that has no room is left out too.
        assert!(!told.contains("Test 9") && !told.contains("Step later"));
        let tests = lines.iter().filter(|line| line.starts_with("  - ")).count();
        assert!(tests == 7 || tests == 8, "{tests}");
        let left = format!("Left out: {} of 13 entries.", 12 - tests);
        assert_eq!(*lines.last().unwrap(), left);
    }
}

#[tokio::test]
async fn a_step_that_failed_before_goes_with_its_first_new_test_or_not_at_all() {
    let (mut with, mut without) = (0, 0);
    for spare in (200..700).step_by(25) {
        let r = Rig::new().await;
        r.play(and_step(failed(1, 0, &[]), "later", &[])).await;
        let mut names: Vec<_> = (0..7).map(|n| format!("{n}{}", "x".repeat(999))).collect();
        names.push(format!("7{}", "x".repeat(spare)));
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        let late = ["a".repeat(100), "b".repeat(900)];
        let m = failed(2, names.len() as u64, &names);
        r.play(and_step(m, "later", &[&late[0], &late[1]])).await;
        let told = r.told().pop().unwrap();
        assert!(told.chars().count() <= 8192);
        assert_eq!(told.contains("Step later"), told.contains(&late[0]));
        *(if told.contains("Step later") {
            &mut with
        } else {
            &mut without
        }) += 1;
    }
    assert!(with > 0 && without > 0, "{with} {without}");
}

#[tokio::test]
async fn a_very_long_name_is_cut() {
    let r = Rig::new().await;
    r.play(failed(1, 2, &[&"a".repeat(9000), "b"])).await;
    let told = r.told().pop().unwrap();
    assert!(told.contains("a…. No earlier pass known.") && told.contains("Test b."));
}

#[tokio::test]
async fn a_long_list_is_cut_between_entries_and_counted() {
    let r = Rig::new().await;
    let names: Vec<_> = (0..300).map(|n| format!("suite::cäse_{n:03}")).collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    r.play(failed(2, 300, &names)).await;
    let [told] = &r.told()[..] else {
        panic!("{:?}", r.told())
    };
    assert!(told.chars().count() <= 8192);
    let lines: Vec<_> = told.lines().collect();
    let entries = &lines[1..lines.len() - 1];
    assert!(
        entries
            .iter()
            .all(|line| line.ends_with(" No earlier pass known."))
    );
    let left = format!("Left out: {} of 301 entries.", 301 - entries.len());
    assert_eq!(*lines.last().unwrap(), left);
    assert!(told.chars().count() > 8100);
}

#[tokio::test]
async fn a_name_has_no_control_characters_in_the_text() {
    let r = Rig::new().await;
    r.play(failed(1, 1, &["a\n- Step\t\u{1b}[1m\u{202e}b"]))
        .await;
    assert!(r.told()[0].ends_with("  - Test a- Step[1mb. No earlier pass known.\n"));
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
    let mut bare = built(1, false);
    bare.env.sender = "builder".into();
    let mut other_host = built(1, false);
    other_host.env.sender = "builder.build-b".into();
    let mut other_tester = passed(1);
    other_tester.env.sender = "tester.test-b".into();
    let mut other_checkout = built(1, false);
    other_checkout.body["checkout_sha"] = json!(sha(2));
    let mut unrun = given("builder/evt.builder.not_run.v2.examples/ok/main", 1);
    unrun.body["checkout_sha"] = json!(sha(2));
    let mut running = built(1, false);
    running.body["steps"][0]["status"] = json!("running");
    let wrong = [
        of_task,
        elsewhere,
        foreign,
        bare,
        other_host,
        other_tester,
        other_checkout,
        unrun,
        running,
    ];
    for (n, mut m) in wrong.into_iter().enumerate() {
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
