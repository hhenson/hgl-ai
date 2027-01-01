//! The proofs of a cut, the reviews of its landings and the blockers, on the kit's hub in
//! memory with a scripted forge, builder and tester. Time is the scripted clock's, and
//! nothing here builds or starts a program.
use std::cell::Cell;

use chrono::{Duration, SecondsFormat};
use futures::FutureExt as _;
use hgl_ai_kit::{
    Draft, Handled, Hub, Running,
    clock::utc_stamp,
    command::{Done, WithValue},
    hub::{HubError, Revision},
    service::Status,
};
use hgl_ai_release::{
    prepare::{Act, Asked, Started},
    status, way,
};
use serde_json::{Value, json};

#[path = "support/fleet.rs"]
mod fleet;
#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/world.rs"]
mod world;
use fleet::{Fleet, answers, event, example, head, landed, receipt};
use world::{Bench, Says, step};

const SETTINGS: &str = "status_by = [\"windows-check\"]\n\
     [release.prepare.gate]\nhgraph = [\"linux-x86_64\"]\nhgl_jetbrains_plugin = [\"linux-x86_64\"]";

/// hgraph with 0.9.41 out and one landing since, #3, which landed on its review. Its proofs
/// are a build on linux-x86_64 by the gate and on macos-arm64 by the list, and the commit
/// status `windows`.
struct Case {
    bench: Bench,
    fleet: Fleet,
    seq: Cell<u64>,
    first: String,
    coordinator: Option<Running>,
    _services: [Running; 2],
}

impl Case {
    async fn new() -> Self {
        let bench = Bench::new();
        bench.settings(SETTINGS);
        let old = bench.world.land("hgraph", "Old (#2)", &[]);
        let at = bench.now() - Duration::days(1);
        bench.world.publish("hgraph", "0.9.41", &old, at);
        let first = bench.world.land("hgraph", "Keep the order (#3)", &[]);
        // What GitHub makes of it is in `rehearse.rs`.
        bench.world.rehearsed("hgraph");
        let forge = bench.adaptor(None).await;
        let (fleet, builder) = Fleet::start(&bench).await;
        let coordinator = bench.coordinator().await;
        let case = Self {
            bench,
            fleet,
            seq: Cell::new(1),
            first: first.clone(),
            coordinator: Some(coordinator),
            _services: [forge, builder],
        };
        case.landed(3, &first, None).await;
        case
    }

    fn event(&self, whole: Value, kind: &str) -> hgl_ai_kit::Message {
        self.seq.set(self.seq.get() + 1);
        event(&self.bench, self.seq.get(), whole, kind)
    }

    async fn landed(&self, pr: u64, commit: &str, issue: Option<u64>) {
        let whole = landed(pr, commit, issue);
        let msg = self.event(whole, "evt.lander.landed.v1");
        // The hub gives an event again that was not taken.
        if self.bench.preparer().landed(&msg).await.is_err() {
            self.bench.preparer().landed(&msg).await.unwrap();
        }
    }

    async fn receipt(&self, whole: Value) {
        let msg = self.event(whole, "evt.roles.receipt.v2");
        self.bench.preparer().receipt(&msg).await.unwrap();
    }

    /// The coordinator says what it did for the task of the issue 800: it asked for the review
    /// of #4, or ended the task.
    async fn decided(&self, action: &str, id: &str) {
        let name = "coordinator/evt.coordinator.decision.v2.examples/ok/review.json";
        let mut whole = example(name);
        whole["env"]["id"] = json!(id);
        whole["env"]["about"] = json!({ "repo": "hgraph", "issue": 800 });
        whole["body"]["action"] = json!(action);
        if action == "review" {
            whole["env"]["about"]["pr"] = json!(4);
            whole["env"]["about"]["head"] = json!(head(4));
        } else {
            (whole["body"]["rule"], whole["body"]["to"]) = (json!("task-end"), Value::Null);
        }
        let msg = self.event(whole, "evt.coordinator.decision.v2");
        self.bench.preparer().decided(&msg).await.unwrap();
    }

    /// A change lands on its review, for the task `issue`.
    async fn fix(&self, pr: u64, issue: Option<u64>) -> String {
        let commit = self
            .bench
            .world
            .land("hgraph", &format!("Fix (#{pr})"), &[]);
        self.landed(pr, &commit, issue).await;
        commit
    }

    /// The owner merges a change by hand, and the lander says so.
    async fn by_hand(&self, pr: u64) -> String {
        let subject = format!("By hand (#{pr})");
        let commit = self.bench.world.land("hgraph", &subject, &[]);
        let mut whole = landed(pr, &commit, None);
        whole["body"].as_object_mut().unwrap().remove("review");
        whole["body"]["mark"] = json!("owner");
        let msg = self.event(whole, "evt.lander.landed.v1");
        self.bench.preparer().landed(&msg).await.unwrap();
        commit
    }

    /// The lander has had its time to say what a landing was.
    async fn unheard(&self) -> Value {
        self.bench.clock.advance(Duration::minutes(15));
        self.look().await
    }

    async fn issue(&self, kind: &str, number: u64, names: &[&str]) {
        self.says(json!({
            "kind": kind, "number": number, "names": names, "closed_at": self.time(),
        }))
        .await;
    }

    /// The forge's time.
    fn time(&self) -> String {
        self.bench.now().to_rfc3339_opts(SecondsFormat::Secs, true)
    }

    /// The forge says something of an issue.
    async fn says(&self, body: Value) {
        let msg = self.told(body);
        self.bench.preparer().issue("hgraph", &msg).await.unwrap();
    }

    fn told(&self, body: Value) -> hgl_ai_kit::Message {
        let name = "forge/evt.forge.issue.v1.examples/ok/closed.json";
        let mut whole = example(name);
        whole["env"]["about"] = json!({ "repo": "hgraph" });
        self.seq.set(self.seq.get() + 1);
        hgl_ai_kit::Message {
            env: serde_json::from_value(whole["env"].take()).unwrap(),
            body,
            place: hgl_ai_kit::hub::Place::new("EVT", self.seq.get()),
        }
    }

    /// The forge edits a title, and says so.
    async fn retitle(&self, number: u64, title: &str) {
        let edit = |board: &mut world::Board| board.open.get_mut(&number).unwrap().0 = title.into();
        edit(&mut self.bench.board.lock().unwrap());
        self.says(json!({ "kind": "issue-edited", "number": number, "title": title }))
            .await;
    }

    fn open(&self, number: u64, title: &str, labels: &[&str]) {
        let labels = labels.iter().map(|l| (*l).to_owned()).collect();
        let mut board = self.bench.board.lock().unwrap();
        board.open.insert(number, (title.into(), labels));
    }

    /// The forge closes an issue, and says so.
    async fn close(&self, number: u64) {
        self.bench.board.lock().unwrap().open.remove(&number);
        self.issue("issue-closed", number, &[]).await;
    }

    fn windows(&self, commit: &str, state: &str, by: &str) {
        let status = json!({
            "context": "windows", "state": state, "by": by, "at": "20261224T055500Z",
            "text": "", "url": "https://builds.example/1",
        });
        let mut board = self.bench.board.lock().unwrap();
        board.statuses.insert(commit.into(), vec![status]);
    }

    async fn prepare(&self) -> Value {
        self.bench.prepare("hgraph", "ask-1").await
    }

    /// The unit after a restart, once.
    async fn look(&self) -> Value {
        self.bench.preparer().advance_all().await;
        self.bench.run("hgraph").await
    }

    /// Everything that the run asked for at its cut passes, and it looks again.
    async fn all_pass(&self) -> Value {
        let run = self.bench.run("hgraph").await;
        for row in run["proofs"].as_array().unwrap() {
            if let Some(id) = row["build"].as_str().filter(|_| row["state"] == "open") {
                self.fleet.pass(&self.bench, id).await;
            }
        }
        self.windows(run["commit"].as_str().unwrap(), "success", "windows-check");
        self.look().await
    }

    async fn status(&self) -> String {
        let operator = self.bench.bus.connect("operator");
        let shown = status::status(&operator, &self.bench.list, &Ok(Vec::new())).await;
        shown.unwrap().text
    }

    fn asked(&self) -> usize {
        self.fleet.asked.lock().unwrap().len()
    }

    /// Those of them that are about a review.
    fn reviews(&self) -> Vec<String> {
        let filed = self.filed().into_iter();
        filed.filter(|title| title.contains("review")).collect()
    }

    /// The titles of the issues that were filed.
    fn filed(&self) -> Vec<String> {
        let all = self.bench.issues.all();
        let title = |i: &Value| i["title"].as_str().unwrap().to_owned();
        all.iter().map(title).collect()
    }
}

fn row<'a>(run: &'a Value, platform: &str) -> &'a Value {
    let mut rows = run["proofs"].as_array().unwrap().iter();
    rows.find(|row| row["platform"] == platform).unwrap()
}

fn build(run: &Value, platform: &str) -> String {
    row(run, platform)["build"].as_str().unwrap().to_owned()
}

/// The states of the proofs, the reviews and the blockers.
fn states(run: &Value) -> [&str; 3] {
    ["proof", "reviews", "blockers"].map(|name| step(run, name)["state"].as_str().unwrap())
}

const DONE: [&str; 3] = ["done"; 3];

// --- The proof on the fleet --------------------------------------------------------------

#[tokio::test]
async fn a_cut_is_built_and_tested_on_each_platform_and_then_goes_on() {
    let case = Case::new().await;
    let run = case.prepare().await;
    let asked = case.fleet.asked.lock().unwrap().clone();
    let asked: Vec<_> = asked.iter().collect();
    let of = |platform: &str, arch: &str| {
        let found = asked.iter().find(|b| b["platform"] == platform).unwrap();
        assert_eq!(
            [
                &found["repo"],
                &found["head"],
                &found["purpose"],
                &found["unit"],
                &found["arch"]
            ],
            [
                &json!("hgraph"),
                &json!(case.first),
                &json!("release"),
                &json!("repository"),
                &json!(arch)
            ]
        );
        found["id"].clone()
    };
    assert_eq!(asked.len(), 2);
    assert_eq!(row(&run, "linux-x86_64")["build"], of("linux", "x86_64"));
    assert_eq!(row(&run, "macos-arm64")["build"], of("macos", "aarch64"));
    let windows = json!({ "platform": "windows-x86_64", "state": "open", "status": "windows" });
    assert_eq!(*row(&run, "windows-x86_64"), windows);
    assert_eq!(states(&run), ["open", "done", "done"]);

    // A build alone is no proof, and nothing is asked for twice.
    let linux = build(&run, "linux-x86_64");
    case.fleet.built(&linux, |_| {}).await;
    let run = case.look().await;
    assert_eq!(row(&run, "linux-x86_64")["state"], "open");
    let text = case.status().await;
    assert!(
        text.contains(&format!("waits for the build {linux}")),
        "{text}"
    );
    let tests = case.fleet.tested(&case.bench, &linux, |_| {}).await;
    let run = case.look().await;
    let passed = json!({
        "platform": "linux-x86_64", "state": "passed", "build": linux, "run": tests,
    });
    assert_eq!(*row(&run, "linux-x86_64"), passed);

    let run = case.all_pass().await;
    assert_eq!(states(&run), DONE);
    assert_eq!(run["commit"], json!(case.first));
    assert_eq!(
        row(&run, "windows-x86_64")["url"],
        "https://builds.example/1"
    );
    assert_eq!((case.asked(), case.filed().len()), (2, 0));
    let own_writes = || {
        let writes = case.bench.bus.writes();
        writes.iter().filter(|w| w.writer == "release").count()
    };
    let writes = own_writes();
    case.look().await;
    assert_eq!(own_writes(), writes);
}

/// hgl-ai#4295: a pass of which steps were left out, by the changed paths or otherwise, is
/// none for a release.
#[tokio::test]
async fn a_pass_that_is_not_of_everything_is_no_proof() {
    type With = fn(&mut Value);
    let of_the_build: [(With, &str); 6] = [
        (|b| b["total_steps"] = json!(3), "step count"),
        (
            |b| b["steps"][0]["changed_paths"] = json!(4),
            "changed paths chose the step compile",
        ),
        (
            |b| b["steps"][0]["selection"] = json!("unavailable"),
            "changed paths chose the step compile",
        ),
        (
            |b| {
                let left = json!({ "name": "docs", "status": "skipped", "selection": "unrelated" });
                b["steps"].as_array_mut().unwrap().push(left);
            },
            "changed paths chose the step docs",
        ),
        (|b| b["steps"] = json!([]), "no step ran"),
        (
            |b| b["dirty"] = json!(true),
            "not made from the commit alone",
        ),
    ];
    let of_the_tests: [(With, &str); 7] = [
        (|t| t["full"] = json!(false), "did not run every test"),
        (
            |t| {
                t["steps"][1] = json!({
                    "name": "contract", "status": "skipped", "trigger_skip": "trigger-mismatch",
                });
            },
            "the step contract was not run",
        ),
        (|t| t["head"] = json!(head(9)), "did not test the build"),
        (|t| t["repo"] = json!("hgl-ai"), "did not test the build"),
        (
            |t| t["asked"]["event"]["build"] = json!("20270101-000000-00000a"),
            "did not test the build",
        ),
        (
            |t| {
                t["total_steps"] = json!(3);
                t["steps"].as_array_mut().unwrap().truncate(1);
                t.as_object_mut().unwrap().remove("full");
            },
            "step count",
        ),
        (
            |t| {
                t["total_steps"] = json!(3);
                t["steps"].as_array_mut().unwrap().truncate(1);
            },
            "step count",
        ),
    ];
    let cases = of_the_build.map(|c| (true, c)).into_iter();
    for (is_build, (with, why)) in cases.chain(of_the_tests.map(|c| (false, c))) {
        let case = Case::new().await;
        let id = build(&case.prepare().await, "linux-x86_64");
        if is_build {
            case.fleet.built(&id, with).await;
            case.fleet.tested(&case.bench, &id, |_| {}).await;
        } else {
            case.fleet.built(&id, |_| {}).await;
            case.fleet.tested(&case.bench, &id, with).await;
        }
        let run = case.look().await;
        assert_eq!(row(&run, "linux-x86_64")["state"], "failed", "{why}");
        let body = case.bench.issues.all()[0]["body"].to_string();
        assert!(body.contains(why), "{why}: {body}");
    }
}

fn reused(from: &str, host: &str) -> Value {
    json!({ "from": from, "how": "pass", "host": host })
}

#[tokio::test]
async fn a_gate_can_supply_a_merge_with_the_same_tree_and_inputs() {
    for change in ["head", "tree", "fingerprint", "truncated"] {
        let case = Case::new().await;
        let id = build(&case.prepare().await, "linux-x86_64");
        let gate = case.fleet.again(&case.bench, &id).await;
        let leader = |b: &mut Value| {
            b["purpose"] = json!("gate");
            b.as_object_mut().unwrap().remove("version");
            match change {
                "head" => b["head"] = json!(head(4)),
                "tree" => b["tree"] = json!(head(91)),
                "fingerprint" => b["fingerprint"] = json!("another plan"),
                _ => b["total_steps"] = json!(3),
            }
            let path = "builder/doc.builder.build.v2.examples/ok/gate-test-plan.json";
            let mut request = example(path)["asked"]["request"].take();
            for key in ["repo", "head"] {
                request["env"]["about"][key] = b[key].clone();
                request["body"][key] = b[key].clone();
            }
            request["body"]["id"] = json!(gate);
            b["asked"]["request"] = request;
        };
        case.fleet.built(&gate, leader).await;
        let stated = |b: &mut Value| b["reused"] = reused(&gate, "build-a");
        case.fleet.built(&id, stated).await;
        case.fleet.tested(&case.bench, &id, |_| {}).await;
        let run = case.look().await;
        let expected = match change {
            "head" => "passed",
            _ => "failed",
        };
        assert_eq!(row(&run, "linux-x86_64")["state"], expected, "{change}");
        assert_eq!(build(&run, "linux-x86_64"), id);
    }
}

#[tokio::test]
async fn reuse_needs_an_independent_original_of_the_same_work() {
    for source in [
        "other platform",
        "self",
        "missing build",
        "replaced build",
        "replaced maker",
        "different tree",
        "different version",
        "different tests",
        "independent builds",
        "source reuses linux",
        "linux reuses source",
    ] {
        let case = Case::new().await;
        let run = case.prepare().await;
        let linux = build(&run, "linux-x86_64");
        let mac = build(&run, "macos-arm64");
        case.fleet.built(&mac, |_| {}).await;
        let other = case.fleet.tested(&case.bench, &mac, |_| {}).await;
        case.fleet.built(&linux, |_| {}).await;
        let complete = |t: &mut Value| t["total_steps"] = json!(3);
        let own = case.fleet.tested(&case.bench, &linux, complete).await;
        let from = match source {
            "other platform" => other,
            "self" => own.clone(),
            _ => {
                let id = case.fleet.again(&case.bench, &linux).await;
                let by = json!({ "by": "20270101-000000-00000a", "override": "fresh" });
                let original = |b: &mut Value| {
                    b["asked"]["request"]["body"]["id"] = json!(id);
                    match source {
                        "independent builds" | "linux reuses source" | "replaced maker" => {}
                        _ => b["reused"] = reused(&linux, "build-a"),
                    }
                    match source {
                        "different tree" => b["tree"] = json!(head(91)),
                        "different version" => b["version"] = json!(head(92)),
                        _ => {}
                    }
                };
                case.fleet.built(&id, original).await;
                if source == "linux reuses source" {
                    let stated = |b: &mut Value| b["reused"] = reused(&id, "build-a");
                    case.fleet.built(&linux, stated).await;
                }
                let tests = |t: &mut Value| match source {
                    "missing build" => {
                        t["build"] = json!("20270101-000000-00000b");
                        t["asked"]["event"]["build"] = t["build"].clone();
                    }
                    "different tests" => t["fingerprint"] = json!("another plan"),
                    _ => {}
                };
                let from = case.fleet.tested(&case.bench, &id, tests).await;
                if source == "replaced build" {
                    case.fleet.built(&id, |b| b["replaced"] = by).await;
                } else if source == "replaced maker" {
                    let maker = case.fleet.again(&case.bench, &id).await;
                    case.fleet.built(&maker, |b| b["replaced"] = by).await;
                    let stated = |b: &mut Value| b["reused"] = reused(&maker, "build-a");
                    case.fleet.built(&id, stated).await;
                }
                from
            }
        };
        let update = |t: &mut Value| t["reused"] = reused(&from, "test-a");
        case.fleet.change_run(&own, update).await;
        let run = case.look().await;
        let expected = match source {
            "source reuses linux" | "linux reuses source" => "passed",
            _ => "failed",
        };
        assert_eq!(row(&run, "linux-x86_64")["state"], expected, "{source}");
        assert_eq!(build(&run, "linux-x86_64"), linux);
        assert_eq!(row(&run, "linux-x86_64")["run"], own);
        assert_eq!(row(&run, "macos-arm64")["state"], "passed");
    }
}

/// Steps that no release runs, by its recipe, take nothing from a proof.
#[tokio::test]
async fn a_step_that_a_release_does_not_run_is_not_missing() {
    let case = Case::new().await;
    let id = build(&case.prepare().await, "linux-x86_64");
    let more = |b: &mut Value| {
        b["total_steps"] = json!(3);
        let steps = b["steps"].as_array_mut().unwrap();
        steps.push(json!({ "name": "a", "status": "skipped", "trigger_skip": "main-only" }));
        let reason = "left out by the landed recipe";
        steps.push(json!({ "name": "b", "status": "skipped", "reason": reason }));
    };
    case.fleet.built(&id, more).await;
    case.fleet.tested(&case.bench, &id, |_| {}).await;
    let run = case.look().await;
    assert_eq!(row(&run, "linux-x86_64")["state"], "passed");
}

/// Work that was replaced proves nothing: the row goes on with what took its place, and where
/// that is another asker's, the unit asks for its own.
#[tokio::test]
async fn work_that_was_replaced_is_no_proof() {
    let case = Case::new().await;
    let run = case.prepare().await;
    let (linux, macos) = (build(&run, "linux-x86_64"), build(&run, "macos-arm64"));
    // The tests were replaced, then the build.
    case.fleet.built(&linux, |_| {}).await;
    let tests = case.fleet.tested(&case.bench, &linux, |_| {}).await;
    case.bench.clock.advance(Duration::minutes(1));
    let by = json!({ "by": "20270101-000000-00000a", "override": "fresh" });
    case.fleet
        .change_run(&tests, |run| run["replaced"] = by.clone())
        .await;
    let run = case.look().await;
    assert_eq!(row(&run, "linux-x86_64")["state"], "open");
    let tests = case.fleet.tested(&case.bench, &linux, |_| {}).await;
    let run = case.look().await;
    assert_eq!(row(&run, "linux-x86_64")["run"], json!(tests));

    case.fleet
        .built(&linux, |b| b["replaced"] = by.clone())
        .await;
    let run = case.look().await;
    assert_eq!(row(&run, "linux-x86_64")["state"], "replaced");
    let fresh = case.fleet.again(&case.bench, &linux).await;
    let run = case.look().await;
    assert_eq!(row(&run, "linux-x86_64")["state"], "open");
    assert_eq!(build(&run, "linux-x86_64"), fresh);

    // The other one states a build of the lander's, which was replaced for the lander.
    let of_lander = case.fleet.again(&case.bench, &macos).await;
    case.fleet
        .built(&of_lander, |b| {
            b["asked"]["request"]["env"]["sender"] = json!("lander");
            b["replaced"] = by.clone();
        })
        .await;
    let asked = case.asked();
    case.fleet
        .built(&macos, |b| {
            b["reused"] = json!({ "from": of_lander, "how": "pass", "host": "build-a" });
        })
        .await;
    case.bench.clock.advance(Duration::minutes(1));
    let run = case.look().await;
    let new = build(&run, "macos-arm64");
    assert!(new > macos && new != of_lander, "{new}");
    assert_eq!(case.asked(), asked + 1);
    assert!(case.filed().is_empty());
}

/// What is later is told by the records and not by their ids, which are of the clocks of the
/// hosts: a build that was asked for again and its tests are found with a clock that is days
/// behind, and by a unit that has read the records before.
#[tokio::test]
async fn work_is_found_whatever_the_clocks_of_the_hosts_say() {
    let case = Case::new().await;
    let unit = case.bench.preparer();
    let look = async || {
        unit.advance_all().await;
        case.bench.run("hgraph").await
    };
    let id = build(&case.prepare().await, "linux-x86_64");
    *case.fleet.behind.lock().unwrap() = Duration::days(3);
    let not_run = |b: &mut Value| b["status"] = json!("not-run");
    case.fleet.built(&id, not_run).await;
    assert_eq!(row(&look().await, "linux-x86_64")["state"], "not_run");
    let again = case.fleet.again(&case.bench, &id).await;
    assert!(again < id);
    let run = look().await;
    assert_eq!(build(&run, "linux-x86_64"), again);
    assert_eq!(row(&run, "linux-x86_64")["state"], "open");

    // Its tests were not run, and then they were, by a clock that is further behind.
    case.fleet.built(&again, |_| {}).await;
    case.fleet.tested(&case.bench, &again, not_run).await;
    assert_eq!(row(&look().await, "linux-x86_64")["state"], "not_run");
    *case.fleet.behind.lock().unwrap() = Duration::days(5);
    let tests = case.fleet.tested(&case.bench, &again, |_| {}).await;
    let run = look().await;
    let passed = json!({
        "platform": "linux-x86_64", "state": "passed", "build": again, "run": tests,
    });
    assert_eq!(*row(&run, "linux-x86_64"), passed);

    // A fresh build takes the place of one, by its name.
    let fresh = case.fleet.fresh(&case.bench, &again).await;
    let run = look().await;
    assert_eq!(build(&run, "linux-x86_64"), fresh);
    assert_eq!(row(&run, "linux-x86_64")["state"], "open");
    // Where that was not run, it is still the one: `status` names it and not the old one.
    case.fleet.built(&fresh, not_run).await;
    let run = look().await;
    assert_eq!(build(&run, "linux-x86_64"), fresh);
    assert_eq!(row(&run, "linux-x86_64")["state"], "not_run");
    // The other row's build is of another request, and stays its own.
    assert_ne!(build(&run, "macos-arm64"), fresh);
}

/// The run states the failure of another build's run. `fresh` replaces that one, which these
/// records do not have, and the new run names it. A run that was stopped is answered by its
/// retry, also where that was stopped too. All of it with ids that sort the other way.
#[tokio::test]
async fn a_fresh_run_answers_for_a_failure_that_was_stated_of_another() {
    let case = Case::new().await;
    let id = build(&case.prepare().await, "linux-x86_64");
    let state = async || row(&case.look().await, "linux-x86_64").clone();
    let behind = |days| *case.fleet.behind.lock().unwrap() = Duration::days(days);
    case.fleet.built(&id, |_| {}).await;
    let leader = "20261101-000000-00000a";
    let fail = |t: &mut Value| {
        t["status"] = json!("fail");
        t["reused"] = json!({ "from": leader, "how": "pass", "host": "test-a" });
    };
    case.fleet.tested(&case.bench, &id, fail).await;
    assert_eq!(state().await["state"], "failed");

    behind(1);
    let stopped = |t: &mut Value| {
        t["status"] = json!("stopped");
        t["replaces"] = json!(leader);
    };
    let first = case.fleet.tested(&case.bench, &id, stopped).await;
    let now = state().await;
    assert_eq!(
        (&now["state"], &now["run"]),
        (&json!("not_run"), &json!(first))
    );
    behind(2);
    let retry = |t: &mut Value| {
        stopped(t);
        t["retry_of"] = json!(first);
    };
    let second = case.fleet.tested(&case.bench, &id, retry).await;
    assert!(second < first);
    let now = state().await;
    assert_eq!(
        (&now["state"], &now["run"]),
        (&json!("not_run"), &json!(second))
    );
    behind(3);
    let passes = |t: &mut Value| {
        t["replaces"] = json!(leader);
        t["retry_of"] = json!(second);
    };
    let third = case.fleet.tested(&case.bench, &id, passes).await;
    let now = state().await;
    assert_eq!(
        (&now["state"], &now["run"]),
        (&json!("passed"), &json!(third))
    );
}

/// A build that was not run is nobody's defect: `status` has the way on, and no issue is
/// filed.
#[tokio::test]
async fn a_build_that_was_not_run_is_asked_for_again_by_its_command() {
    let case = Case::new().await;
    let id = build(&case.prepare().await, "linux-x86_64");
    let gone = |b: &mut Value| {
        b["status"] = json!("not-run");
        b["reason"] = json!("no builder has room");
    };
    case.fleet.built(&id, gone).await;
    let run = case.look().await;
    assert_eq!(row(&run, "linux-x86_64")["state"], "not_run");
    let text = case.status().await;
    assert!(text.contains(&format!("hgl-ai build again {id}")), "{text}");
    case.bench.clock.advance(Duration::minutes(1));
    let again = case.fleet.again(&case.bench, &id).await;
    let run = case.all_pass().await;
    assert_eq!(build(&run, "linux-x86_64"), again);
    assert!(case.filed().is_empty());
    case.fleet.pass(&case.bench, &again).await;
    assert_eq!(states(&case.look().await), DONE);
}

#[tokio::test]
async fn without_its_settings_nothing_is_asked_for() {
    for (settings, why) in [
        ("", "`gate.hgraph`"),
        (
            "[release.prepare.gate]\nhgraph = [\"linux-x86_64\"]",
            "`status_by`",
        ),
    ] {
        let case = Case::new().await;
        case.bench.settings(settings);
        let run = case.prepare().await;
        assert_eq!(states(&run), ["open"; 3]);
        assert_eq!((case.asked(), case.filed().len()), (0, 0));
        let text = case.status().await;
        assert!(text.contains(why), "{text}");
        // A setting needs no restart, and no command.
        case.bench.settings(SETTINGS);
        case.look().await;
        assert_eq!(case.asked(), 2);
        assert!(!case.status().await.contains(why));
    }
}

// --- What the operator is told of -----------------------------------------------------------

/// One alert for each platform, and another once a fresh attempt was not run either. A build
/// that failed has an issue, and none.
#[tokio::test]
async fn a_proof_that_was_not_run_is_told_once_for_each_attempt() {
    let case = Case::new().await;
    let run = case.prepare().await;
    let not_run = async |id: &str| {
        let gone = |b: &mut Value| {
            b["status"] = json!("not-run");
            b["reason"] = json!("no builder has room");
        };
        case.fleet.built(id, gone).await;
    };
    let linux = build(&run, "linux-x86_64");
    let macos = build(&run, "macos-arm64");
    not_run(&linux).await;
    not_run(&macos).await;
    for _ in 0..3 {
        case.look().await;
    }
    let mut both = [format!("not_run {linux}"), format!("not_run {macos}")];
    both.sort();
    let mut told = case.bench.causes();
    told.sort();
    assert_eq!(told, both);
    let alerts = case.bench.alerts();
    let of_linux = alerts.iter().find(|a| a.2["of"] == linux.as_str()).unwrap();
    assert_eq!(of_linux.1, "hgraph");
    let body = &of_linux.2;
    assert_eq!(body["command"], format!("hgl-ai build again {linux}"));
    assert_eq!(
        [&body["what"], &body["run"], &body["step"], &body["version"]],
        ["run", "ask-1", "proof", "0.9.42"]
    );

    case.bench.clock.advance(Duration::minutes(1));
    let again = case.fleet.again(&case.bench, &linux).await;
    case.look().await;
    assert_eq!(case.bench.alerts().len(), 2);
    not_run(&again).await;
    case.look().await;
    case.look().await;
    assert_eq!(case.bench.causes()[2..], [format!("not_run {again}")]);
    fails(&case, &again).await;
    case.look().await;
    assert_eq!((case.bench.alerts().len(), case.filed().len()), (3, 1));
}

#[tokio::test]
async fn a_landing_that_no_receipt_can_name_is_told_once() {
    let case = Case::new().await;
    let commit = case.bench.world.land("hgraph", "By hand", &[]);
    case.prepare().await;
    case.unheard().await;
    // Its issue asks an agent only to say what the change is.
    case.close(800).await;
    case.look().await;
    assert_eq!(case.bench.causes(), [format!("no_receipt {commit}")]);
    let body = &case.bench.alerts()[0].2;
    let command = body["command"].as_str().unwrap();
    assert!(command.contains("override publish hgraph"), "{body}");
    // One that an agent can review is none.
    let case = unreviewed().await;
    case.look().await;
    assert_eq!(case.reviews().len(), 1);
    assert!(case.bench.alerts().is_empty());
}

/// What may go by itself is told of after `stop_wait`, and once it was gone, anew. A look that
/// does not come so far does not find it gone.
#[tokio::test]
async fn a_label_that_stays_missing_is_told_once() {
    let case = Case::new().await;
    let missing = |labels: &[&str]| {
        let labels = labels.iter().map(|l| (*l).to_owned()).collect();
        case.bench.board.lock().unwrap().no_label = labels;
    };
    missing(&["release-blocker"]);
    case.prepare().await;
    assert!(case.bench.alerts().is_empty());
    // Gone before its time.
    missing(&[]);
    case.look().await;
    case.bench.clock.advance(Duration::minutes(15));
    case.look().await;
    assert!(case.bench.alerts().is_empty());

    missing(&["release-blocker"]);
    let began = utc_stamp(case.bench.now());
    let next = case.bench.preparer().advance_all().await;
    assert_eq!(next, case.bench.now() + Duration::minutes(15));
    case.bench.clock.set(next);
    case.look().await;
    let told = ["setting release-blocker"];
    assert_eq!(case.bench.causes(), told);
    let body = &case.bench.alerts()[0].2;
    assert_eq!(
        (&body["at"], &body["command"]),
        (&json!(began), &Value::Null)
    );
    // Without `gate` no look comes to the blockers; and with a new cut each starts again.
    case.bench.settings("stop_wait = \"1m\"");
    case.look().await;
    case.bench.clock.advance(Duration::minutes(1));
    case.look().await;
    let both = ["setting release-blocker", "setting gate.hgraph"];
    assert_eq!(case.bench.causes(), both);
    case.bench.settings(SETTINGS);
    case.look().await;
    assert_eq!(case.bench.causes(), both);
    // There, and missing again.
    missing(&[]);
    case.look().await;
    missing(&["release-blocker"]);
    case.look().await;
    case.bench.clock.advance(Duration::minutes(15));
    case.look().await;
    assert_eq!(case.bench.causes()[2..], told);
}

/// A look that a missing setting ends sees nothing of the statuses, so their stop goes on. It
/// does not begin there either.
#[tokio::test]
async fn an_answer_that_cannot_be_read_is_told_once_over_a_missing_setting() {
    let case = Case::new().await;
    let read = |can: bool| case.bench.board.lock().unwrap().no_statuses = !can;
    let without = SETTINGS.split_once('\n').unwrap().1;
    let later = async || {
        case.bench.clock.advance(Duration::minutes(15));
        case.look().await;
    };
    read(false);
    case.prepare().await;
    case.bench.settings(without);
    case.look().await;
    later().await;
    // Of the statuses it is not known whether they can be read by now.
    assert_eq!(case.bench.causes(), ["setting status_by"]);
    case.bench.settings(SETTINGS);
    case.look().await;
    let told = ["setting status_by", "unread commit-statuses"];
    assert_eq!(case.bench.causes(), told);
    case.bench
        .settings(&format!("stop_wait = \"1h\"\n{without}"));
    case.look().await;
    case.bench.settings(SETTINGS);
    case.look().await;
    later().await;
    assert_eq!(case.bench.causes(), told);
    // Read once, it is over.
    read(true);
    case.look().await;
    read(false);
    case.look().await;
    later().await;
    assert_eq!(case.bench.causes()[2..], told[1..]);
}

/// The document of what a run waits for cannot be read, which stops the run. Of that the
/// operator is told, and what else was told of has not ended.
#[tokio::test]
async fn a_run_that_its_own_document_stops_is_told_of() {
    const KEY: &str = "doc.release.waits.hgraph";
    let case = Case::new().await;
    case.bench
        .settings(&format!("retry_for = \"1m\"\n{SETTINGS}"));
    case.bench.board.lock().unwrap().no_label = vec!["release-blocker".into()];
    case.prepare().await;
    case.bench.clock.advance(Duration::minutes(15));
    case.look().await;
    let label = "setting release-blocker";
    assert_eq!(case.bench.causes(), [label]);

    let unit = case.bench.unit();
    let good = unit.doc_get(KEY).await.unwrap().unwrap();
    let bad = json!({ "run": 4 });
    let at = unit.doc_update(KEY, bad, good.revision).await.unwrap();
    case.look().await;
    case.bench.clock.advance(Duration::minutes(1));
    case.look().await;
    case.look().await;
    let run = case.bench.run("hgraph").await;
    assert_eq!(run["stop"]["id"], case.bench.alerts()[1].0);
    assert_eq!(case.bench.causes(), [label, "stopped"]);

    unit.doc_update(KEY, good.value, at).await.unwrap();
    let on = |run: &mut Value| {
        run.as_object_mut().unwrap().remove("stop");
        let steps = run["steps"].as_array_mut().unwrap();
        steps.retain(|s| s["state"] != "stopped");
    };
    case.bench.change("hgraph", on).await;
    case.look().await;
    case.look().await;
    assert_eq!(case.bench.causes(), [label, "stopped"]);
}

// --- The commit status -------------------------------------------------------------------

#[tokio::test]
async fn a_commit_status_counts_by_who_set_it_and_is_asked_for_when_it_is_late() {
    let case = Case::new().await;
    let commit = case.first.clone();
    case.prepare().await;
    let state = async || row(&case.look().await, "windows-x86_64")["state"].clone();
    case.windows(&commit, "success", "somebody");
    assert_eq!(state().await, "open");
    case.windows(&commit, "pending", "windows-check");
    assert_eq!(state().await, "open");
    // The next look is when it is late.
    let next = case.bench.preparer().advance_all().await;
    assert!(next <= case.bench.now() + Duration::hours(3));
    assert!(case.filed().is_empty());
    case.bench.clock.advance(Duration::hours(3));
    case.windows(&commit, "success", "somebody");
    assert_eq!(state().await, "not_run");
    assert_eq!(
        case.filed(),
        ["Release 0.9.42: the proof on windows-x86_64 is missing"]
    );
    let text = case.status().await;
    assert!(text.contains("Issue hgraph#800 asks for it"), "{text}");
    // Closing the issue is no proof. Once nothing came of that, there is another.
    case.close(800).await;
    state().await;
    assert_eq!(case.filed().len(), 1);
    case.bench.clock.advance(Duration::hours(3));
    state().await;
    assert_eq!(case.filed().len(), 2);
    case.windows(&commit, "success", "windows-check");
    assert_eq!(state().await, "passed");
    assert_eq!(states(&case.all_pass().await), DONE);
}

/// A status that cannot be read now is not what it was at the last look.
#[tokio::test]
async fn a_commit_status_that_cannot_be_read_is_not_passed() {
    let case = unreviewed().await;
    let run = case.all_pass().await;
    assert_eq!(states(&run), ["done", "open", "done"]);
    let commit = run["commit"].as_str().unwrap().to_owned();
    // It fails since, and the last receipt comes while the forge does not answer.
    case.windows(&commit, "failure", "windows-check");
    case.bench.board.lock().unwrap().no_statuses = true;
    case.receipt(receipt(4, 800, "clean")).await;
    let run = case.look().await;
    assert_eq!(states(&run), ["open", "done", "done"]);
    assert_eq!(row(&run, "windows-x86_64")["state"], "open");
    let text = case.status().await;
    assert!(
        text.contains("commit statuses of the cut are not known"),
        "{text}"
    );
    case.bench.board.lock().unwrap().no_statuses = false;
    let run = case.look().await;
    assert_eq!(row(&run, "windows-x86_64")["state"], "failed");
    case.windows(&commit, "success", "windows-check");
    assert_eq!(states(&case.look().await), DONE);
}

/// hgl-ai#3802: the failing check on Windows files its own issue, which is then the one.
#[tokio::test]
async fn a_failed_commit_status_with_a_p1_of_its_own_gets_no_second_issue() {
    let case = Case::new().await;
    case.windows(&case.first, "failure", "windows-check");
    case.open(900, "[P1] Windows fails on main: 3 tests", &["bug"]);
    let run = case.prepare().await;
    assert_eq!(row(&run, "windows-x86_64")["state"], "failed");
    assert!(case.filed().is_empty());
    let text = case.status().await;
    assert!(text.contains("Issue hgraph#900 asks for it"), "{text}");
    let fix = case.fix(4, Some(900)).await;
    case.close(900).await;
    let run = case.look().await;
    assert_eq!(run["commit"], json!(fix));
    assert_eq!(states(&case.all_pass().await), DONE);
}

/// The P1 comes after the status was found missing, while no issue could be filed for it. It
/// is then the one, also once there is room.
#[tokio::test]
async fn a_p1_that_names_the_commit_status_later_is_taken_for_a_cause_without_an_issue() {
    let case = Case::new().await;
    case.bench.settings(&format!("max_issues = 1\n{SETTINGS}"));
    let run = case.prepare().await;
    fails(&case, &build(&run, "linux-x86_64")).await;
    case.look().await;
    case.windows(&case.first, "failure", "windows-check");
    case.look().await;
    assert_eq!(case.filed().len(), 1);
    case.open(900, "[P1] windows fails on main", &["bug"]);
    case.look().await;
    case.bench.settings(SETTINGS);
    case.look().await;
    assert_eq!(case.filed().len(), 1);
    let text = case.status().await;
    assert!(text.contains("Issue hgraph#900 asks for it"), "{text}");
}

/// The unit's own issue is closed, and a P1 for the same status comes while the unit waits for
/// what comes of that: no other is filed beside it.
#[tokio::test]
async fn a_p1_that_comes_after_the_issue_was_closed_is_the_next_one() {
    let case = Case::new().await;
    case.windows(&case.first, "failure", "windows-check");
    case.prepare().await;
    case.close(800).await;
    case.look().await;
    case.open(900, "[P1] windows fails on main", &["bug"]);
    case.look().await;
    case.bench.clock.advance(Duration::hours(3));
    case.look().await;
    assert_eq!(case.filed().len(), 1);
    let text = case.status().await;
    assert!(text.contains("Issue hgraph#900 asks for it"), "{text}");
}

/// The forge adaptor does not say what came of the comment. The run goes on, and the comment
/// is asked for again until there is an answer.
#[tokio::test]
async fn a_comment_that_is_not_answered_is_asked_for_again_and_holds_nothing() {
    let case = unreviewed().await;
    case.all_pass().await;
    case.bench.board.lock().unwrap().no_comments = true;
    case.receipt(receipt(4, 800, "clean")).await;
    assert_eq!(states(&case.look().await), DONE);
    // Until then the operator is to be told that the unit does not publish.
    case.unheard().await;
    let next = case.bench.preparer().advance_all().await;
    assert_eq!(next, case.bench.now() + Duration::hours(1));
    assert!(case.bench.issues.comments().is_empty());
    case.bench.board.lock().unwrap().no_comments = false;
    for _ in 0..2 {
        case.look().await;
    }
    let comments = case.bench.issues.comments();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["number"], 800);
}

/// A newer receipt has findings before the comment was taken: the issue is needed again, and
/// nothing says that it can be closed until it is not.
#[tokio::test]
async fn a_comment_that_is_late_is_not_said_of_an_issue_that_is_needed_again() {
    let case = unreviewed().await;
    let over = |case: &Case| case.bench.issues.comments().len() - found(case).len();
    case.bench.board.lock().unwrap().no_comments = true;
    case.receipt(receipt(4, 800, "clean")).await;
    assert_eq!(states(&case.look().await), ["open", "done", "done"]);
    case.receipt(receipt(4, 800, "findings")).await;
    case.bench.board.lock().unwrap().no_comments = false;
    assert_eq!(states(&case.look().await), ["open", "open", "done"]);
    assert_eq!((over(&case), found(&case).len()), (0, 1));
    case.receipt(receipt(4, 800, "clean")).await;
    assert_eq!(states(&case.look().await), ["open", "done", "done"]);
    case.look().await;
    assert_eq!(over(&case), 1);
}

// --- What failed -------------------------------------------------------------------------

async fn fails(case: &Case, id: &str) {
    let fail = |b: &mut Value| {
        b["status"] = json!("fail");
        b["steps"] = json!([{ "name": "compile", "status": "fail", "exit": 1 }]);
    };
    case.fleet.built(id, fail).await;
}

#[tokio::test]
async fn a_failed_proof_has_one_issue_and_a_landing_that_closes_it_moves_the_cut() {
    let case = Case::new().await;
    let id = build(&case.prepare().await, "linux-x86_64");
    fails(&case, &id).await;
    let run = case.look().await;
    assert_eq!(row(&run, "linux-x86_64")["state"], "failed");
    // A restart files no second one, nor does the next look.
    for _ in 0..2 {
        case.look().await;
    }
    assert_eq!(
        case.filed(),
        ["Release 0.9.42: the proof on linux-x86_64 failed"]
    );
    let issue = &case.bench.issues.all()[0];
    let body = issue["body"].as_str().unwrap();
    for part in [&case.first, &id, "failed at compile"] {
        assert!(body.contains(part), "{part}: {body}");
    }
    let text = case.status().await;
    let command = format!("override publish hgraph {} --reason", case.first);
    assert!(
        text.contains("Issue hgraph#800 asks for it") && text.contains(&command),
        "{text}"
    );

    // Another change is not the mend, nor is one after it part of the cut.
    let other = case.fix(4, Some(77)).await;
    assert_eq!(case.look().await["commit"], json!(case.first));
    let fix = case.fix(5, Some(800)).await;
    case.fix(6, None).await;
    case.close(800).await;
    case.bench.clock.advance(Duration::minutes(1));
    let run = case.look().await;
    assert_eq!(run["commit"], json!(fix));
    assert_eq!(run["version"], "0.9.42");
    let changes = run["changes"].as_array().unwrap();
    let commits: Vec<_> = changes.iter().map(|c| c["commit"].clone()).collect();
    assert_eq!(commits, [json!(case.first), json!(other), json!(fix)]);
    assert!(run["note"].as_str().unwrap().contains("Fix"));
    // It is proven from the start.
    assert_eq!(states(&run), ["open", "done", "done"]);
    let asked = case.fleet.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 4);
    assert!(asked[2..].iter().all(|b| b["head"] == json!(fix)));
    let run = case.all_pass().await;
    assert_eq!((states(&run), &run["commit"]), (DONE, &json!(fix)));
    assert_eq!(case.filed().len(), 1);
}

#[tokio::test]
async fn an_issue_that_is_closed_without_a_change_builds_the_same_cut_again() {
    let case = Case::new().await;
    let id = build(&case.prepare().await, "linux-x86_64");
    fails(&case, &id).await;
    case.look().await;
    case.bench.clock.advance(Duration::minutes(1));
    case.close(800).await;
    let run = case.look().await;
    let second = build(&run, "linux-x86_64");
    assert!(second > id);
    assert_eq!(row(&run, "linux-x86_64")["state"], "open");
    assert_eq!(run["commit"], json!(case.first));
    // It fails again, which is a cause again.
    fails(&case, &second).await;
    case.look().await;
    assert_eq!(case.filed().len(), 2);
    // `build again` or `fresh` is as good, and the issue is then no matter.
    case.bench.clock.advance(Duration::minutes(1));
    let third = case.fleet.again(&case.bench, &second).await;
    case.look().await;
    case.fleet.pass(&case.bench, &third).await;
    let run = case.all_pass().await;
    assert_eq!((states(&run), &run["commit"]), (DONE, &json!(case.first)));
    assert_eq!(case.filed().len(), 2);
    // The second issue is open, and is told that nothing waits for it. The first was closed.
    let comments = case.bench.issues.comments();
    let numbers: Vec<_> = comments.iter().map(|c| c["number"].clone()).collect();
    assert_eq!(numbers, [json!(801)]);
}

/// The issue is closed, and opened again before anything came of that: it asks for the status
/// still, so there is no second one.
#[tokio::test]
async fn an_issue_that_is_opened_again_is_the_one_that_asks() {
    let case = Case::new().await;
    case.windows(&case.first, "failure", "windows-check");
    case.prepare().await;
    assert_eq!(case.filed().len(), 1);
    case.close(800).await;
    case.look().await;
    let text = case.status().await;
    let closed = "Issue hgraph#800, which asked for it, is closed";
    assert!(text.contains(closed), "{text}");
    let title = "Release 0.9.42: the proof on windows-x86_64 is missing";
    case.says(json!({ "kind": "issue-opened", "number": 800, "title": title }))
        .await;
    case.bench.clock.advance(Duration::hours(4));
    case.look().await;
    assert_eq!(case.filed().len(), 1);
    let text = case.status().await;
    assert!(text.contains("Issue hgraph#800 asks for it"), "{text}");
}

// --- The reviews -------------------------------------------------------------------------

#[tokio::test]
async fn a_landing_without_a_review_waits_for_a_receipt_of_its_head() {
    let case = Case::new().await;
    let by = |mark: &str, unmet: &str| {
        let mark = mark.to_owned();
        let unmet = unmet.to_owned();
        move |mut whole: Value| {
            let body = whole["body"].as_object_mut().unwrap();
            body.remove("review");
            body.insert("mark".into(), json!(mark));
            if mark == "override" {
                let line = json!({ "item": 2, "name": unmet, "status": "missing", "record": "" });
                let words = json!({
                    "request": "ov-1", "by": "operator", "reason": "it is urgent",
                    "unmet": [line],
                });
                body.insert("override".into(), words);
            }
            whole
        }
    };
    // Each landing, and whether it landed on its review.
    let mut missing = Vec::new();
    for (pr, mark, unmet, reviewed) in [
        (4, "override", "gate", true),
        (5, "override", "receipt", false),
        (6, "override", "findings", false),
        (7, "owner", "", false),
        // By rules that ask for no review of it.
        (8, "rules", "", true),
    ] {
        let commit = case
            .bench
            .world
            .land("hgraph", &format!("Change (#{pr})"), &[]);
        let whole = by(mark, unmet)(landed(pr, &commit, None));
        let msg = case.event(whole, "evt.lander.landed.v1");
        case.bench.preparer().landed(&msg).await.unwrap();
        if !reviewed {
            missing.push(format!(
                "Release 0.9.42: review #{pr}, which landed without one"
            ));
        }
    }
    let run = case.prepare().await;
    assert_eq!(states(&run), ["open", "open", "done"]);
    assert_eq!(case.filed(), missing);

    // What is no review of the head that landed.
    let mut other = receipt(5, 800, "clean");
    (other["env"]["about"]["head"], other["body"]["head"]) = (json!(head(99)), json!(head(99)));
    case.receipt(other).await;
    case.receipt(receipt(5, 800, "findings")).await;
    case.receipt(receipt(5, 12, "clean")).await;
    let mut other = receipt(6, 801, "clean");
    other["env"]["sender"] = json!("lander");
    case.receipt(other).await;
    let mut other = receipt(7, 802, "clean");
    other["env"]["seat_parts"]["role"] = json!("impl");
    case.receipt(other).await;
    let mut other = receipt(7, 802, "clean");
    other["body"]["pr"] = json!(5);
    case.receipt(other).await;
    assert_eq!(states(&case.look().await)[1], "open");
    let text = case.status().await;
    assert_eq!(
        text.matches("landed without a clean review").count(),
        3,
        "{text}"
    );

    for (pr, issue) in [(5, 800), (6, 801), (7, 802)] {
        case.receipt(receipt(pr, issue, "clean")).await;
    }
    let run = case.look().await;
    assert_eq!(states(&run)[1], "done");
    assert_eq!(states(&case.all_pass().await), DONE);
    assert_eq!(case.filed(), missing);
}

/// The newest receipt of the head counts, also where an older one comes after it.
#[tokio::test]
async fn an_older_receipt_does_not_take_the_place_of_a_newer_one() {
    let case = Case::new().await;
    case.by_hand(4).await;
    case.prepare().await;
    let old = case.event(receipt(4, 800, "clean"), "evt.roles.receipt.v2");
    case.receipt(receipt(4, 800, "findings")).await;
    case.bench.preparer().receipt(&old).await.unwrap();
    assert_eq!(states(&case.look().await)[1], "open");
}

/// Only a receipt for the issue that asks for the review counts, whenever another one came.
#[tokio::test]
async fn a_receipt_for_another_task_does_not_pass_a_landing() {
    let case = Case::new().await;
    case.receipt(receipt(4, 12, "clean")).await;
    case.by_hand(4).await;
    assert_eq!(states(&case.prepare().await)[1], "open");
    assert_eq!(case.reviews().len(), 1);
    let body = case.bench.issues.all()[0]["body"].to_string();
    assert!(body.contains("with this issue as its task"), "{body}");
    case.receipt(receipt(4, 12, "clean")).await;
    assert_eq!(states(&case.look().await)[1], "open");
    case.receipt(receipt(4, 800, "clean")).await;
    // Neither do later findings for the old task take it away.
    case.receipt(receipt(4, 12, "findings")).await;
    assert_eq!(states(&case.look().await)[1], "done");
    // The issue is told that nothing waits for it, once.
    case.look().await;
    let comments = case.bench.issues.comments();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["number"], 800);
}

/// A merge whose landing the lander has not told of yet: an old receipt for the head that the
/// merge names does not pass it, and no issue is filed until the lander has had its time.
#[tokio::test]
async fn a_landing_that_is_not_told_of_yet_is_waited_for() {
    let case = Case::new().await;
    case.receipt(receipt(4, 12, "clean")).await;
    let commit = case.bench.world.land("hgraph", "Change (#4)", &[]);
    case.bench.world.merged("hgraph", &head(4));
    let run = case.prepare().await;
    assert_eq!(states(&run)[1], "open");
    let next = case.bench.preparer().advance_all().await;
    assert_eq!(next, case.bench.now() + Duration::minutes(15));
    assert!(case.filed().is_empty());
    let text = case.status().await;
    assert!(
        text.contains("The lander has not said yet how 1 of"),
        "{text}"
    );
    case.landed(4, &commit, None).await;
    let run = case.look().await;
    assert_eq!(states(&run)[1], "done");
    assert!(!case.status().await.contains("The lander has not said"));
    assert!(case.filed().is_empty());
}

/// The issue is the landing's, and not the run's: another run asks by the same one, and takes
/// the receipt that came for it. So does one for a landing with no pull request.
#[tokio::test]
async fn a_later_run_files_no_second_issue_for_a_landing() {
    let case = Case::new().await;
    case.by_hand(4).await;
    case.bench.world.land("hgraph", "With no number", &[]);
    case.bench.world.land("hgraph", "Nor has this", &[]);
    case.prepare().await;
    assert_eq!(case.filed().len(), 3);
    let again = async |ask: &str| {
        case.bench
            .change("hgraph", |run| {
                run["state"] = json!("withdrawn");
                run["ended_at"] = json!(utc_stamp(case.bench.now()));
            })
            .await;
        case.bench.clock.advance(Duration::minutes(1));
        case.bench.prepare("hgraph", ask).await
    };
    let run = again("ask-2").await;
    assert_eq!(run["state"], "preparing");
    assert_eq!(states(&run)[1], "open");
    assert_eq!(case.filed().len(), 3);
    let text = case.status().await;
    for issue in ["hgraph#800", "hgraph#801", "hgraph#802"] {
        assert!(text.contains(&format!("Its issue is {issue}")), "{text}");
    }
    case.receipt(receipt(4, 800, "clean")).await;
    again("ask-3").await;
    let text = case.status().await;
    assert!(!text.contains("hgraph#800") && text.contains("hgraph#801"));
    assert_eq!(case.filed().len(), 3);
}

/// Nor where the first run went before it knew the number: the next one asks for the same issue.
#[tokio::test]
async fn an_issue_whose_number_was_lost_with_its_run_is_not_filed_again() {
    for pr in [Some(4), None] {
        let case = Case::new().await;
        match pr {
            Some(pr) => case.by_hand(pr).await,
            None => case.bench.world.land("hgraph", "With no number", &[]),
        };
        case.bench.board.lock().unwrap().no_number = true;
        case.prepare().await;
        let first = case.filed();
        assert_eq!(first.len(), 1, "{pr:?}");
        case.bench
            .change("hgraph", |run| {
                run["state"] = json!("withdrawn");
                run["ended_at"] = json!(utc_stamp(case.bench.now()));
            })
            .await;
        case.bench.board.lock().unwrap().no_number = false;
        case.bench.clock.advance(Duration::minutes(1));
        case.bench.prepare("hgraph", "ask-2").await;
        assert_eq!(case.filed(), first, "{pr:?}");
        let text = case.status().await;
        assert!(text.contains("Its issue is hgraph#800"), "{text}");
    }
}

/// Nor where the next run stops once more, when the landing has the number and the run has not.
#[tokio::test]
async fn an_issue_that_the_landing_has_is_not_filed_again_after_a_second_stop() {
    let whole = async |after: Option<usize>| {
        let case = Case::new().await;
        case.by_hand(4).await;
        case.bench.board.lock().unwrap().no_number = true;
        case.prepare().await;
        case.bench
            .change("hgraph", |run| {
                run["state"] = json!("withdrawn");
                run["ended_at"] = json!(utc_stamp(case.bench.now()));
            })
            .await;
        case.bench.board.lock().unwrap().no_number = false;
        case.bench.clock.advance(Duration::minutes(1));
        let before = case.bench.bus.writes().len();
        let unit = case.bench.preparer();
        unit.start("hgraph", "ask-2", None).await.unwrap();
        if let Some(after) = after {
            case.bench.bus.cut("doc.release.waits.hgraph", after);
        }
        unit.advance_all().await;
        case.look().await;
        assert_eq!(case.filed().len(), 1, "{after:?}");
        let text = case.status().await;
        assert!(text.contains("Its issue is hgraph#800"), "{text}");
        let writes = case.bench.bus.writes().split_off(before);
        let waits = writes
            .iter()
            .filter(|w| w.name == "doc.release.waits.hgraph");
        waits.count()
    };
    let writes = whole(None).await;
    assert!(writes >= 3, "{writes}");
    for after in 0..writes {
        whole(Some(after)).await;
    }
}

/// One from before the unit kept its rows: the lander said nothing of it here. The merge has
/// the head, so a receipt can still name it.
#[tokio::test]
async fn a_landing_from_before_the_rows_is_passed_by_a_receipt() {
    let case = Case::new().await;
    case.bench.world.land("hgraph", "Older (#4)", &[]);
    case.bench.world.merged("hgraph", &head(4));
    case.prepare().await;
    assert_eq!(states(&case.unheard().await)[1], "open");
    assert_eq!(
        case.filed(),
        ["Release 0.9.42: review #4, which landed without one"]
    );
    let body = case.bench.issues.all()[0]["body"].to_string();
    assert!(body.contains(&head(4)), "{body}");
    // Closing it is no review, and there is no second one, however long that takes.
    case.close(800).await;
    case.look().await;
    case.bench.clock.advance(Duration::days(1));
    assert_eq!(states(&case.look().await)[1], "open");
    let mut other = receipt(4, 800, "clean");
    (other["env"]["about"]["head"], other["body"]["head"]) = (json!(head(5)), json!(head(5)));
    case.receipt(other).await;
    assert_eq!(states(&case.look().await)[1], "open");
    let text = case.status().await;
    assert!(text.contains("Its issue is hgraph#800"), "{text}");
    case.receipt(receipt(4, 800, "clean")).await;
    assert_eq!(states(&case.look().await)[1], "done");
    assert_eq!(states(&case.all_pass().await), DONE);
    assert_eq!(case.reviews().len(), 1);
    // It is closed already, so there is nothing to say on it.
    let comments = case.bench.issues.comments();
    assert!(comments.iter().all(|c| c["number"] != 800), "{comments:?}");
}

#[tokio::test]
async fn historical_merges_with_the_same_number_keep_separate_reviews() {
    let case = Case::new().await;
    let mut earlier = receipt(4, 12, "findings");
    earlier["env"]["about"]["head"] = json!(head(5));
    earlier["body"]["head"] = json!(head(5));
    case.receipt(earlier).await;
    let place = case.seq.get();
    for (subject, number) in [("Import (#4)", 4), ("Follow-up (#4)", 5)] {
        case.bench.world.land("hgraph", subject, &[]);
        case.bench.world.merged("hgraph", &head(number));
    }
    case.prepare().await;
    case.unheard().await;
    let requests = case.bench.reviews.taken();
    assert_eq!(requests.len(), 2);
    for (_, about, body) in &requests {
        if about["head"] == head(5) {
            assert_eq!(body["findings"], json!([place]));
        } else {
            assert!(body["findings"].is_null());
        }
    }
    case.look().await;
    assert_eq!(case.bench.reviews.taken(), requests);
    for swapped in [true, false] {
        for (i, (_, about, _)) in requests.iter().enumerate() {
            let target = if swapped { 1 - i } else { i };
            let issue = requests[target].1["issue"].as_u64().unwrap();
            let mut answer = receipt(4, issue, "clean");
            answer["env"]["about"]["head"] = about["head"].clone();
            answer["body"]["head"] = about["head"].clone();
            case.receipt(answer).await;
        }
        let expected = if swapped { "open" } else { "done" };
        assert_eq!(states(&case.look().await)[1], expected);
    }
    assert_eq!(states(&case.all_pass().await), DONE);
    assert_eq!(case.filed().len(), 2);
}

#[tokio::test]
async fn a_concurrent_landing_or_filing_cannot_take_another_merges_row() {
    use hgl_ai_release::{reviews, waits};

    for event in [true, false] {
        let case = Case::new().await;
        let first = case.bench.world.land("hgraph", "Import (#4)", &[]);
        case.bench.world.merged("hgraph", &head(5));
        case.prepare().await;
        let second = case.bench.world.land("hgraph", "Follow-up (#4)", &[]);
        let hub = case.bench.unit();
        let gate = case.bench.bus.gate("get:doc.release.landing.hgraph.4");
        let paused = async {
            if event {
                let msg = case.event(landed(4, &second, None), "evt.lander.landed.v1");
                reviews::landed(&hub, &msg).await.unwrap();
            } else {
                let new = reviews::Filing {
                    commit: second.clone(),
                    first: utc_stamp(case.bench.now()),
                    issue: waits::Asked {
                        head: Some(head(4)),
                        key: "second".into(),
                        title: "Follow-up".into(),
                        body: "Review the follow-up".into(),
                    },
                };
                let filed = reviews::filing(&hub, "hgraph", Some(4), new).await;
                assert_eq!(filed.unwrap().commit, second);
            }
        };
        let other = async {
            gate.reached().await;
            case.unheard().await;
            gate.open();
        };
        tokio::join!(paused, other);
        let primary = landing(&case).await;
        assert_eq!(primary["asked"]["commit"], first);
        assert_eq!(primary["asked"]["issue"], 800);
        let key = format!("doc.release.landing.hgraph.4.{second}");
        let separate = hub.doc_get(&key).await.unwrap().unwrap().value;
        let field = if event { "landed" } else { "filing" };
        assert_eq!(separate[field]["commit"], second);
        assert!(primary[field].is_null());
    }
}

#[tokio::test]
async fn a_late_head_corrects_the_instructions_on_the_existing_issue_once() {
    for lost in [false, true] {
        late_head(lost).await;
    }
}

async fn late_head(lost: bool) {
    let case = Case::new().await;
    let commit = case.bench.world.land("hgraph", "By hand (#4)", &[]);
    case.prepare().await;
    case.bench.board.lock().unwrap().no_number = lost;
    case.unheard().await;
    case.bench.board.lock().unwrap().no_number = false;
    case.bench.clock.advance(Duration::minutes(1));
    let body = case.bench.issues.all()[0]["body"].to_string();
    assert!(body.contains("close this issue"));
    let mut whole = landed(4, &commit, None);
    whole["body"].as_object_mut().unwrap().remove("review");
    whole["body"]["mark"] = json!("owner");
    let msg = case.event(whole, "evt.lander.landed.v1");
    for _ in 0..2 {
        case.bench.preparer().landed(&msg).await.unwrap();
        case.look().await;
    }
    assert!(case.status().await.contains(&head(4)));
    let requests = case.bench.reviews.taken();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].1["issue"], 800);
    assert_eq!(requests[0].1["head"], head(4));
    let comments = case.bench.issues.comments();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["number"], 800);
    let words = comments[0]["body"].as_str().unwrap();
    assert!(words.contains(&head(4)) && words.contains("open or reopen"));
    case.receipt(receipt(4, 800, "clean")).await;
    assert_eq!(states(&case.look().await)[1], "done");
    assert_eq!(case.filed().len(), 1);
}

/// With no pull request, or no head that is known, no receipt can name what landed. The issue
/// and `status` say what passes it, once.
#[tokio::test]
async fn a_landing_that_no_receipt_can_name_is_passed_by_the_override_only() {
    for subject in ["By hand", "Squashed (#4)"] {
        let case = Case::new().await;
        case.bench.world.land("hgraph", subject, &[]);
        case.prepare().await;
        assert_eq!(states(&case.unheard().await)[1], "open");
        assert!(case.filed()[0].ends_with("can have no review"));
        let body = case.bench.issues.all()[0]["body"].to_string();
        assert!(
            body.contains("Only the operator's `hgl-ai release override publish`")
                && !body.contains("goes on by itself"),
            "{body}"
        );
        case.receipt(receipt(4, 800, "clean")).await;
        case.close(800).await;
        for _ in 0..2 {
            assert_eq!(states(&case.look().await)[1], "open");
            case.bench.clock.advance(Duration::days(1));
        }
        assert_eq!(case.reviews().len(), 1);
        let text = case.status().await;
        let command = format!(
            "override publish hgraph {} --reason",
            case.bench.run("hgraph").await["commit"].as_str().unwrap()
        );
        assert!(
            text.contains("only `override publish` passes it. Its issue is hgraph#800")
                && text.contains(&command),
            "{text}"
        );
    }
}

/// #4 landed without a review, and its issue is 800.
async fn unreviewed() -> Case {
    let case = Case::new().await;
    case.bench.world.land("hgraph", "Change (#4)", &[]);
    case.bench.world.merged("hgraph", &head(4));
    case.prepare().await;
    case.unheard().await;
    assert_eq!(case.reviews().len(), 1);
    case
}

/// The review finds something: the landing that mends it, with the issue as its task, stands
/// with that receipt for the clean one.
#[tokio::test]
async fn what_a_review_found_is_mended_by_a_landing_that_closes_its_issue() {
    let case = unreviewed().await;
    case.receipt(receipt(4, 800, "findings")).await;
    assert_eq!(states(&case.look().await)[1], "open");
    assert!(
        case.status()
            .await
            .contains("its newest receipt has findings")
    );
    let mend = case.fix(5, Some(800)).await;
    case.close(800).await;
    case.bench.clock.advance(Duration::minutes(1));
    let run = case.look().await;
    assert_eq!(run["commit"], json!(mend));
    assert_eq!(states(&run)[1], "done");
    assert_eq!(states(&case.all_pass().await), DONE);
    assert_eq!(case.reviews().len(), 1);
    // A later receipt that finds more is not mended by an earlier landing.
    case.receipt(receipt(4, 800, "findings")).await;
    assert_eq!(states(&case.look().await)[1], "open");
    // It has its issue, which another landing can close.
    assert_eq!(case.reviews().len(), 1);
    let more = case.fix(6, Some(800)).await;
    let run = case.look().await;
    assert_eq!(run["commit"], json!(more));
    assert_eq!(states(&run)[1], "done");
}

/// A landing alone, with no review that found something, stands for none. The cut moves once
/// for it, and not for each landing after it.
#[tokio::test]
async fn a_landing_that_closes_the_issue_without_a_review_does_not_pass_it() {
    let case = unreviewed().await;
    let mend = case.fix(5, Some(800)).await;
    case.close(800).await;
    case.bench.clock.advance(Duration::minutes(1));
    let run = case.look().await;
    assert_eq!(run["commit"], json!(mend));
    assert_eq!(states(&run)[1], "open");
    case.bench.world.land("hgraph", "By hand", &[]);
    case.bench.clock.advance(Duration::days(1));
    assert_eq!(case.look().await["commit"], json!(mend));
    // The review came after it, so it mended nothing that was found.
    case.receipt(receipt(4, 800, "findings")).await;
    assert_eq!(states(&case.look().await)[1], "open");
    case.receipt(receipt(4, 800, "clean")).await;
    let run = case.look().await;
    assert_eq!((states(&run)[1], &run["commit"]), ("done", &json!(mend)));
    assert_eq!(case.reviews().len(), 1);
}

#[tokio::test]
async fn no_more_issues_are_open_than_the_setting_allows() {
    let case = Case::new().await;
    case.bench.settings(&format!("max_issues = 2\n{SETTINGS}"));
    for pr in 4..=7 {
        let subject = format!("Merge pull request #{pr}");
        case.bench.world.land("hgraph", &subject, &[]);
        case.bench.world.title("hgraph", pr, "Change");
    }
    case.prepare().await;
    case.unheard().await;
    assert_eq!(case.filed().len(), 2);
    let text = case.status().await;
    assert!(text.contains(", and 1 more: no issue yet"), "{text}");
}

// --- Asking for a review -------------------------------------------------------------------

/// The one row of the landing #4.
async fn landing(case: &Case) -> Value {
    let unit = case.bench.unit();
    let doc = unit.doc_get("doc.release.landing.hgraph.4").await;
    doc.unwrap().unwrap().value
}

/// The unit's comments that say what a review found.
fn found(case: &Case) -> Vec<Value> {
    let mut comments = case.bench.issues.comments();
    comments.retain(|c| c["key"].as_str().unwrap().starts_with("findings:"));
    comments
}

/// Once its issue is there, the coordinator is asked, once, with all that it needs.
#[tokio::test]
async fn the_review_of_a_landing_is_asked_for_once() {
    let case = Case::new().await;
    // The findings that it landed with are given to the reviewer.
    case.receipt(receipt(4, 12, "findings")).await;
    let place = case.seq.get();
    let commit = case.by_hand(4).await;
    case.prepare().await;
    for _ in 0..3 {
        case.bench.clock.advance(Duration::hours(2));
        case.look().await;
    }
    let taken = case.bench.reviews.taken();
    assert_eq!(taken.len(), 1, "{taken:?}");
    let (_, about, body) = &taken[0];
    let whole = json!({ "repo": "hgraph", "issue": 800, "pr": 4, "head": head(4) });
    assert_eq!(*about, whole);
    let base = landed(4, &commit, None)["body"]["merge"]["previous_main"].clone();
    assert_eq!(*body, json!({ "base": base, "findings": [place] }));
    let text = case.status().await;
    for part in [
        "hgraph#4 (",
        &head(4),
        "Its issue is hgraph#800. A reviewer is asked for it since",
        "(decision review-1)",
        "hgl-ai release override publish hgraph ",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
}

/// Without the lander's word, the base is the landing before it.
#[tokio::test]
async fn the_base_of_a_landing_that_the_lander_did_not_tell_of_is_its_first_parent() {
    let case = unreviewed().await;
    let taken = case.bench.reviews.taken();
    assert_eq!(taken[0].2, json!({ "base": case.first }));
}

/// The hub goes away at each write of the landing's row in turn: before the id is saved, and
/// between the sending and the answer. The next start sends the same request.
#[tokio::test]
async fn a_stop_around_the_sending_asks_once() {
    let whole = async |cut: Option<usize>| {
        let case = Case::new().await;
        case.by_hand(4).await;
        let before = case.bench.bus.writes().len();
        if let Some(after) = cut {
            case.bench.bus.cut(ROW, after);
        }
        case.prepare().await;
        case.look().await;
        case.look().await;
        assert_eq!(case.bench.reviews.taken().len(), 1, "{cut:?}");
        assert_eq!(case.filed().len(), 1, "{cut:?}");
        let id = &case.bench.reviews.taken()[0].0;
        let row = landing(&case).await;
        assert_eq!(row["request"]["id"], json!(id), "{cut:?}");
        assert_eq!(row["request"]["tried"]["answer"]["is"], "asked", "{cut:?}");
        let writes = case.bench.bus.writes().split_off(before);
        writes.iter().filter(|w| w.name == ROW).count()
    };
    let writes = whole(None).await;
    // The issue before and after it is filed, the request, and its answer.
    assert_eq!(writes, 4);
    for after in 0..writes {
        whole(Some(after)).await;
    }
}

/// It stops when the request is saved and not sent: the next start sends the saved one.
#[tokio::test]
async fn a_request_that_was_saved_and_not_sent_goes_out_as_it_was_saved() {
    let case = Case::new().await;
    case.by_hand(4).await;
    // The issue before and after it is filed, and the request.
    let gates = [(); 3].map(|()| case.bench.bus.gate("wrote:doc.release.landing.hgraph.4"));
    gates[..2].iter().for_each(|gate| gate.open());
    let unit = case.bench.preparer();
    unit.start("hgraph", "ask-1", None).await.unwrap();
    tokio::select! {
        _ = unit.advance_all() => panic!("it went past the gate"),
        () = gates[2].reached() => {}
    }
    let saved = landing(&case).await["request"].clone();
    assert_eq!(saved["tried"], Value::Null);
    assert!(saved["id"].is_string() && case.bench.reviews.taken().is_empty());
    case.look().await;
    case.look().await;
    let taken = case.bench.reviews.taken();
    assert_eq!(taken.len(), 1);
    assert_eq!(json!(taken[0].0), saved["id"]);
}

/// Nobody serves it. The run goes on with the rest, and `status` says so. After `look_every`
/// the same request is sent again, and not before.
#[tokio::test]
async fn a_coordinator_that_does_not_serve_the_request_is_asked_again_by_the_same_id() {
    let case = Case::new().await;
    case.bench.reviews.say(Says::NotServed);
    case.by_hand(4).await;
    let run = case.prepare().await;
    assert_eq!(states(&run), ["open", "open", "done"]);
    let first = landing(&case).await["request"]["id"].clone();
    let text = case.status().await;
    assert!(
        text.contains("has not taken it: it does not serve the request") && text.contains(&head(4)),
        "{text}"
    );
    let sent = |case: &Case| {
        let calls = case.bench.bus.sent_calls().into_iter();
        let calls = calls.filter(|(kind, _)| kind == "req.coordinator.review");
        calls.map(|(_, id)| json!(id)).collect::<Vec<_>>()
    };
    case.look().await;
    assert_eq!(sent(&case), std::slice::from_ref(&first));
    case.bench.reviews.say(Says::Asked);
    case.bench.clock.advance(Duration::hours(1));
    case.look().await;
    assert_eq!(sent(&case), [first.clone(), first]);
}

/// The coordinator is not there at all. The unit waits `ask_wait` for it, once in a look.
#[tokio::test]
async fn a_coordinator_that_is_silent_is_waited_for_once_in_a_look() {
    let mut case = Case::new().await;
    case.coordinator.take().unwrap().stop().await.unwrap();
    case.by_hand(4).await;
    case.by_hand(5).await;
    let unit = case.bench.preparer();
    unit.start("hgraph", "ask-1", None).await.unwrap();
    let sent = |hub: &hgl_ai_kit::hub::memory::MemoryHub| {
        let calls = hub.sent_calls().into_iter();
        calls
            .filter(|(kind, _)| kind == "req.coordinator.review")
            .count()
    };
    let late = async {
        case.bench.bus.until(|hub| sent(hub) == 1).await;
        case.bench.clock.advance(Duration::minutes(1));
    };
    tokio::join!(unit.advance_all(), late);
    assert_eq!(sent(&case.bench.bus), 1);
    let text = case.status().await;
    assert!(
        text.contains("the unit coordinator did not answer"),
        "{text}"
    );
    assert!(
        text.contains("The coordinator is not asked for the review yet"),
        "{text}"
    );
}

/// No reviewer is free: it is asked again after `look_every`, each time by a new id, since
/// the old one keeps its answer. Then one is.
#[tokio::test]
async fn while_no_reviewer_is_free_it_is_asked_again() {
    let case = Case::new().await;
    case.bench.reviews.say(Says::NotYet);
    case.by_hand(4).await;
    case.prepare().await;
    case.look().await;
    assert_eq!(case.bench.reviews.taken().len(), 1);
    let text = case.status().await;
    assert!(
        text.contains("no reviewer is free. It is asked again"),
        "{text}"
    );
    let next = case.bench.preparer().advance_all().await;
    assert_eq!(next, case.bench.now() + Duration::hours(1));
    case.bench.clock.advance(Duration::hours(1));
    case.look().await;
    case.bench.reviews.say(Says::Asked);
    case.bench.clock.advance(Duration::hours(1));
    case.look().await;
    case.bench.clock.advance(Duration::days(1));
    case.look().await;
    let taken = case.bench.reviews.taken();
    assert_eq!(taken.len(), 3);
    let ids: std::collections::BTreeSet<_> = taken.iter().map(|t| &t.0).collect();
    assert_eq!(ids.len(), 3);
    assert!(case.status().await.contains("A reviewer is asked for it"));
}

/// What waiting does not mend is not asked for again, and `status` has the reason.
#[tokio::test]
async fn a_request_that_is_refused_for_good_is_not_made_again() {
    let case = Case::new().await;
    case.bench.reviews.say(Says::Refused);
    case.by_hand(4).await;
    case.prepare().await;
    case.bench.clock.advance(Duration::days(1));
    case.look().await;
    assert_eq!(case.bench.reviews.taken().len(), 1);
    let text = case.status().await;
    assert!(
        text.contains("refused the review for good at")
            && text.contains("the writers of the pull request are not known")
            && text.contains("hgl-ai release override publish hgraph"),
        "{text}"
    );
}

/// What the review found is written on the issue, once, where nobody is notified by it. The
/// landing that mends it stands with it for a clean receipt, and nothing more is asked for.
#[tokio::test]
async fn findings_are_written_on_the_issue_and_mended_by_a_landing() {
    let case = unreviewed().await;
    let mut whole = receipt(4, 800, "findings");
    whole["body"]["evidence"] = json!("```\n@someone token=abcdefghijkl0123 is lost");
    whole["body"]["findings"] = json!([{ "rule": "PC-4" }]);
    let msg = case.event(whole, "evt.roles.receipt.v2");
    for _ in 0..2 {
        case.bench.preparer().receipt(&msg).await.unwrap();
        case.look().await;
    }
    let comments = found(&case);
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert_eq!(comments[0]["number"], 800);
    let body = comments[0]["body"].as_str().unwrap();
    for part in [
        "#4 at ",
        &head(4),
        "````text\n```\n@someone",
        "- PC-4",
        "needs an author",
    ] {
        assert!(body.contains(part), "{part}: {body}");
    }
    assert!(!body.contains("abcdefghijkl0123"), "{body}");
    assert!(case.status().await.contains("The review has findings"));

    let mend = case.fix(5, Some(800)).await;
    case.close(800).await;
    case.bench.clock.advance(Duration::minutes(1));
    let run = case.look().await;
    assert_eq!((states(&run)[1], &run["commit"]), ("done", &json!(mend)));
    assert_eq!(case.bench.reviews.taken().len(), 1);
}

#[tokio::test]
async fn findings_are_cut_by_the_setting_and_asked_for_until_they_are_written() {
    let case = unreviewed().await;
    case.bench
        .settings(&format!("max_findings = 10\n{SETTINGS}"));
    case.bench.board.lock().unwrap().no_comments = true;
    let mut whole = receipt(4, 800, "findings");
    whole["body"]["evidence"] = json!("0123456789 and more");
    case.receipt(whole).await;
    case.look().await;
    assert!(found(&case).is_empty());
    case.bench.board.lock().unwrap().no_comments = false;
    // What was kept is written, whatever the setting is by then.
    case.bench.settings(SETTINGS);
    case.look().await;
    case.look().await;
    let comments = found(&case);
    assert_eq!(comments.len(), 1);
    let body = comments[0]["body"].as_str().unwrap();
    assert!(body.contains("\n0123456789\n[cut here]\n"), "{body}");
}

/// A refusal of the forge adaptor can pass: the findings are asked for again, under their one
/// key, until it says that they are there. `status` says so meanwhile.
#[tokio::test]
async fn findings_that_the_forge_adaptor_refuses_are_asked_for_again() {
    let case = unreviewed().await;
    let why = "not confirmed in time: the forge answered 429. Ask again with the same key.";
    case.bench.board.lock().unwrap().refuses_comments = Some(why.into());
    case.receipt(receipt(4, 800, "findings")).await;
    for _ in 0..2 {
        case.look().await;
        let next = case.bench.preparer().advance_all().await;
        assert_eq!(next, case.bench.now() + Duration::hours(1));
        let text = case.status().await;
        assert!(
            text.contains("not on the issue yet: not confirmed in time: the forge answered 429"),
            "{text}"
        );
        case.bench.clock.advance(Duration::hours(1));
    }
    assert!(found(&case).is_empty());
    case.bench.board.lock().unwrap().refuses_comments = None;
    case.look().await;
    case.look().await;
    assert_eq!(found(&case).len(), 1);
    let text = case.status().await;
    assert!(text.contains("What it found is on the issue."), "{text}");
}

/// A declined comment is not asked for again, since its key keeps that answer. `status` does not
/// say that it is there.
#[tokio::test]
async fn findings_that_the_forge_declines_are_said_to_be_missing() {
    let case = unreviewed().await;
    case.bench.board.lock().unwrap().declines_comments = true;
    case.receipt(receipt(4, 800, "findings")).await;
    let place = case.seq.get();
    case.look().await;
    case.bench.board.lock().unwrap().declines_comments = false;
    case.look().await;
    assert!(found(&case).is_empty());
    let text = case.status().await;
    for part in [
        "The review has findings",
        "The forge declined the comment",
        &format!("see the receipt, at EVT {place}."),
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
}

/// The issue is closed by hand after findings, and nothing landed for it: one more review is
/// asked for, with both. One closing is one request, however often it is told of.
#[tokio::test]
async fn an_issue_that_is_closed_by_hand_after_findings_gets_one_more_review() {
    let case = unreviewed().await;
    // A closing before the findings answers none.
    case.close(800).await;
    case.look().await;
    case.receipt(answers(receipt(4, 800, "findings"), 4000))
        .await;
    let first = case.seq.get();
    case.look().await;
    assert_eq!(case.bench.reviews.taken().len(), 1);

    let close = async || {
        case.bench.clock.advance(Duration::minutes(1));
        let at = case.time();
        for _ in 0..2 {
            let told = json!({ "kind": "issue-closed", "number": 800, "closed_at": at });
            case.says(told).await;
            case.look().await;
            case.look().await;
        }
        at
    };
    let at = close().await;
    // The bridge sends its old answer again, which is no answer to the new request.
    case.receipt(answers(receipt(4, 800, "findings"), 4000))
        .await;
    case.look().await;
    let taken = case.bench.reviews.taken();
    assert_eq!(taken.len(), 2);
    let body = json!({
        "base": case.first, "findings": [first], "closing": { "closed_at": at },
    });
    assert_eq!(taken[1].2, body);
    let row = landing(&case).await;
    assert_eq!(row["request"]["tried"]["answer"]["decision"], "review-2");
    let text = case.status().await;
    assert!(text.contains("it has to be opened again"), "{text}");

    // The second review finds something too, and it is closed by hand again.
    case.receipt(receipt(4, 800, "findings")).await;
    let second = case.seq.get();
    case.look().await;
    assert_eq!(case.bench.reviews.taken().len(), 2);
    assert_eq!(found(&case).len(), 2);
    close().await;
    let taken = case.bench.reviews.taken();
    assert_eq!(taken.len(), 3);
    assert_eq!(taken[2].2["findings"], json!([first, second]));
    case.receipt(receipt(4, 800, "clean")).await;
    let run = case.look().await;
    assert_eq!(
        (states(&run)[1], &run["commit"]),
        ("done", &json!(case.bench.world.main("hgraph")))
    );
    assert_eq!(
        (case.bench.reviews.taken().len(), case.reviews().len()),
        (3, 1)
    );
}

/// The issue is closed while its review is out, and the coordinator ends that: the next look
/// asks for the review again, under a new id. It is the same if the issue was opened again
/// before the unit looked. While the coordinator has not ended it, however long that takes, it
/// is not asked for again.
#[tokio::test]
async fn a_closing_while_the_review_is_out_asks_for_it_again() {
    for quick in [false, true] {
        let case = unreviewed().await;
        case.decided("review", "review-1").await;
        case.close(800).await;
        if quick {
            case.issue("issue-opened", 800, &[]).await;
        }
        for _ in 0..3 {
            case.bench.clock.advance(Duration::hours(1));
            case.look().await;
            let text = case.status().await;
            let stands = match quick {
                true => "(decision review-1)",
                false => "it has to be opened again",
            };
            assert!(text.contains(stands), "{quick}: {text}");
        }
        assert_eq!(case.bench.reviews.taken().len(), 1);

        case.decided("closed", "end-1").await;
        let mut asked = 1;
        if !quick {
            case.bench.reviews.say(Says::Closed);
            case.look().await;
            let text = case.status().await;
            assert!(text.contains("is closed: open it again"), "{text}");
            case.issue("issue-opened", 800, &[]).await;
            case.bench.reviews.say(Says::Asked);
            case.bench.clock.advance(Duration::hours(1));
            asked += 1;
        }
        case.look().await;
        asked += 1;
        let next = format!("review-{asked}");
        case.decided("review", &next).await;
        for _ in 0..3 {
            case.bench.clock.advance(Duration::hours(1));
            case.look().await;
        }
        let taken = case.bench.reviews.taken();
        assert_eq!(taken.len(), asked, "{quick}");
        let ids: std::collections::BTreeSet<_> = taken.iter().map(|t| &t.0).collect();
        assert_eq!(ids.len(), asked);
        assert!(taken.iter().all(|t| t.2 == taken[0].2), "{taken:?}");
        let text = case.status().await;
        assert!(text.contains(&format!("(decision {next})")), "{text}");

        case.receipt(receipt(4, 800, "clean")).await;
        assert_eq!(states(&case.look().await)[1], "done");
        assert_eq!(case.reviews().len(), 1);
    }
}

/// The review that was asked for after a closing has findings, and the unit is told of them
/// late. The coordinator has them and nothing is out, so a request now would start a review
/// that knows nothing of them, and its clean receipt would pass over them.
#[tokio::test]
async fn findings_that_are_told_late_are_not_passed_over_by_another_review() {
    let case = unreviewed().await;
    case.decided("review", "review-1").await;
    case.close(800).await;
    case.issue("issue-opened", 800, &[]).await;
    case.decided("closed", "end-1").await;
    case.look().await;
    case.decided("review", "review-2").await;
    for _ in 0..3 {
        case.bench.clock.advance(Duration::hours(1));
        case.look().await;
    }
    assert_eq!(case.bench.reviews.taken().len(), 2);
    case.receipt(receipt(4, 800, "findings")).await;
    case.bench.clock.advance(Duration::hours(1));
    let run = case.look().await;
    assert_eq!(states(&run)[1], "open");
    assert_eq!(case.bench.reviews.taken().len(), 2);
    assert!(case.status().await.contains("The review has findings"));
}

/// The coordinator takes a request before it hears of the closing, also one after an opening
/// that the unit knows of: it ends that review too, and the unit asks again.
#[tokio::test]
async fn a_review_that_was_asked_for_behind_the_closing_is_asked_for_again() {
    let case = Case::new().await;
    case.bench.reviews.say(Says::NotYet);
    case.by_hand(4).await;
    case.prepare().await;
    case.close(800).await;
    case.issue("issue-opened", 800, &[]).await;
    case.bench.reviews.say(Says::Asked);
    case.bench.clock.advance(Duration::hours(1));
    case.look().await;
    case.decided("review", "review-2").await;
    case.look().await;
    assert_eq!(case.bench.reviews.taken().len(), 2);
    case.decided("closed", "end-1").await;
    case.look().await;
    assert_eq!(case.bench.reviews.taken().len(), 3);
}

/// The answer to a request is lost, and by the time that it is sent again its review has ended.
/// The id keeps its answer, so a new one follows.
#[tokio::test]
async fn an_answer_that_names_a_review_that_has_ended_asks_again() {
    let case = Case::new().await;
    case.by_hand(4).await;
    // The issue before and after it is filed, and the request, are written. The answer is not.
    case.bench.bus.cut("doc.release.landing.hgraph.4", 3);
    case.prepare().await;
    let request = landing(&case).await["request"].clone();
    assert_eq!(request["tried"], Value::Null);
    assert_eq!(case.bench.reviews.taken().len(), 1);
    case.decided("review", "review-1").await;
    case.close(800).await;
    case.issue("issue-opened", 800, &[]).await;
    case.decided("closed", "end-1").await;
    case.look().await;
    assert_eq!(landing(&case).await["request"]["id"], request["id"]);
    case.look().await;
    let taken = case.bench.reviews.taken();
    assert_eq!(taken.len(), 2);
    assert_ne!(json!(taken[1].0), request["id"]);
}

/// The bridge sends the old findings again while the next review is out. That copy is no answer
/// to it, so a closing that is over before the unit looks still asks for the review again.
#[tokio::test]
async fn a_copy_of_the_findings_does_not_hide_a_closing() {
    let case = unreviewed().await;
    let findings = || answers(receipt(4, 800, "findings"), 4000);
    case.decided("review", "review-1").await;
    case.receipt(findings()).await;
    case.look().await;
    case.close(800).await;
    case.decided("closed", "end-1").await;
    case.look().await;
    assert_eq!(case.bench.reviews.taken().len(), 2);
    case.decided("review", "review-2").await;
    case.receipt(findings()).await;
    case.issue("issue-opened", 800, &[]).await;
    case.bench.clock.advance(Duration::minutes(1));
    case.close(800).await;
    case.issue("issue-opened", 800, &[]).await;
    case.look().await;
    assert_eq!(case.bench.reviews.taken().len(), 2);
    case.decided("closed", "end-2").await;
    case.look().await;
    assert_eq!(case.bench.reviews.taken().len(), 3);
}

/// After findings the issue is closed by hand. The coordinator wants it open: the closing stays
/// in each request, also in the one that is made once the issue is open again. It is the same
/// where the coordinator takes the first one before it hears of the closing, and so ends it.
#[tokio::test]
async fn a_closing_after_findings_stays_in_the_request_once_the_issue_is_open_again() {
    for late in [false, true] {
        let case = unreviewed().await;
        case.decided("review", "review-1").await;
        case.receipt(receipt(4, 800, "findings")).await;
        let place = case.seq.get();
        case.look().await;
        case.bench.clock.advance(Duration::minutes(1));
        let at = case.time();
        case.bench
            .reviews
            .say(if late { Says::Asked } else { Says::Closed });
        case.close(800).await;
        case.look().await;
        assert_eq!(case.bench.reviews.taken().len(), 2);
        if late {
            case.decided("review", "review-2").await;
        }
        case.decided("closed", "end-1").await;
        case.bench.reviews.say(Says::Closed);
        case.bench.clock.advance(Duration::hours(1));
        case.look().await;
        assert_eq!(case.bench.reviews.taken().len(), 3, "{late}");
        let text = case.status().await;
        assert!(text.contains("is closed: open it again"), "{text}");

        case.issue("issue-opened", 800, &[]).await;
        case.bench.reviews.say(Says::Asked);
        for _ in 0..3 {
            case.bench.clock.advance(Duration::hours(1));
            case.look().await;
        }
        let taken = case.bench.reviews.taken();
        assert_eq!(taken.len(), 4, "{late}");
        let body = json!({
            "base": case.first, "findings": [place], "closing": { "closed_at": at },
        });
        assert!(taken[1..].iter().all(|t| t.2 == body), "{taken:?}");
    }
}

/// What a clean receipt has settled is not asked for again.
#[tokio::test]
async fn a_closing_after_a_clean_receipt_asks_for_nothing() {
    let case = unreviewed().await;
    case.decided("review", "review-1").await;
    case.receipt(receipt(4, 800, "clean")).await;
    case.close(800).await;
    case.decided("closed", "end-1").await;
    for _ in 0..2 {
        let run = case.look().await;
        assert_eq!(states(&run)[1], "done");
        case.bench.clock.advance(Duration::hours(2));
    }
    let row = landing(&case).await;
    assert_eq!(row["request"]["tried"]["answer"]["is"], "asked");
    assert_eq!(case.bench.reviews.taken().len(), 1);
}

/// Closed while no run was open, or opened again before the unit looked.
#[tokio::test]
async fn a_closing_is_kept_without_a_run_and_ends_with_a_reopening() {
    for reopened in [false, true] {
        let case = unreviewed().await;
        case.receipt(receipt(4, 800, "findings")).await;
        case.look().await;
        case.bench
            .change("hgraph", |run| {
                run["state"] = json!("withdrawn");
                run["ended_at"] = json!(utc_stamp(case.bench.now()));
            })
            .await;
        case.bench.clock.advance(Duration::minutes(1));
        case.close(800).await;
        if reopened {
            case.issue("issue-opened", 800, &[]).await;
        }
        case.bench.prepare("hgraph", "ask-2").await;
        let asked = if reopened { 1 } else { 2 };
        assert_eq!(case.bench.reviews.taken().len(), asked, "{reopened}");
        assert_eq!(case.reviews().len(), 1);
    }
}

/// While the lander may still say that a landing closed the issue, no review is asked for.
#[tokio::test]
async fn a_closing_by_a_landing_that_is_not_told_of_yet_asks_for_no_review() {
    let case = unreviewed().await;
    case.receipt(receipt(4, 800, "findings")).await;
    case.look().await;
    let mend = case.bench.world.land("hgraph", "Fix (#5)", &[]);
    case.close(800).await;
    case.look().await;
    assert_eq!(case.bench.reviews.taken().len(), 1);
    case.landed(5, &mend, Some(800)).await;
    let run = case.look().await;
    assert_eq!((states(&run)[1], &run["commit"]), ("done", &json!(mend)));
    assert_eq!(case.bench.reviews.taken().len(), 1);
}

const HOST_B: &str = "{ identity = \"bridge.host-b\", through_seq = SEQ }";

/// The receipts of the tests come from the bridge of host-b. Once that is revoked through its
/// place, the receipt does not count, also where every step had held, and the unit asks anew.
#[tokio::test]
async fn a_receipt_by_a_bridge_that_is_revoked_since_counts_no_longer() {
    let case = unreviewed().await;
    case.receipt(receipt(4, 800, "clean")).await;
    let place = case.seq.get();
    assert_eq!(states(&case.all_pass().await), DONE);
    let upto = |seq: u64| HOST_B.replace("SEQ", &seq.to_string());
    // Through an earlier place, or another bridge: it counts.
    case.bench.revoked(&format!(
        "{}, {{ identity = \"bridge.host-a\" }}",
        upto(place - 1)
    ));
    assert_eq!(states(&case.look().await), DONE);
    case.bench.revoked(&upto(place));
    let run = case.look().await;
    assert_eq!(states(&run), ["done", "open", "done"]);
    let taken = case.bench.reviews.taken();
    assert_eq!(taken.len(), 2);
    assert_eq!(taken[1].2, json!({ "base": case.first }));
    let text = case.status().await;
    assert!(text.contains("by a bridge that is revoked"), "{text}");
    case.look().await;
    assert_eq!(
        (case.bench.reviews.taken().len(), case.reviews().len()),
        (2, 1)
    );
    // The bridge has a new key, and what it sends now counts.
    case.receipt(receipt(4, 800, "clean")).await;
    assert_eq!(states(&case.look().await), DONE);
    assert_eq!(case.bench.reviews.taken().len(), 2);
}

/// The revoked bridge sends its old answer again after the place: that is still the old one.
/// A landing that landed on its review does not go by receipts here.
#[tokio::test]
async fn a_copy_of_a_revoked_receipt_does_not_count() {
    let case = unreviewed().await;
    let answer = |request: u64| answers(receipt(4, 800, "clean"), request);
    case.receipt(answer(4000)).await;
    let place = case.seq.get();
    case.bench
        .revoked(&HOST_B.replace("SEQ", &place.to_string()));
    case.receipt(answer(4000)).await;
    assert_eq!(states(&case.look().await)[1], "open");
    // An answer to another request than the revoked one is no copy.
    case.receipt(answer(4001)).await;
    assert_eq!(states(&case.look().await)[1], "done");
}

/// A clean receipt counts only with all that the lander asks of one, so none can come again as
/// a new one after its bridge was revoked. Findings hold the release all the same.
#[tokio::test]
async fn a_clean_receipt_without_a_checkout_that_holds_does_not_count() {
    let case = unreviewed().await;
    type Spoil = fn(&mut Value);
    let spoils: [(&str, Spoil); 9] = [
        ("no checkout", |r| {
            r["body"]
                .as_object_mut()
                .unwrap()
                .remove("receipt_checkout");
        }),
        ("another main", |r| {
            r["body"]["receipt_checkout"]["main"] = json!(head(1));
        }),
        ("another base", |r| {
            r["body"]["receipt_checkout"]["base"] = json!(head(1));
        }),
        ("no account", |r| {
            r["env"].as_object_mut().unwrap().remove("account");
        }),
        ("no model", |r| {
            r["env"].as_object_mut().unwrap().remove("model");
        }),
        ("another model", |r| r["env"]["model"] = json!("another")),
        ("another identity", |r| {
            r["body"]["receipt_identity"] = json!(["reviewer", "gpt", "another"]);
        }),
        ("no evidence", |r| r["body"]["evidence"] = json!(" ")),
        ("a seat of another task", |r| {
            r["env"]["seat_parts"]["issue"] = json!(12);
            r["body"]["reviewer"]["issue"] = json!(12);
        }),
    ];
    for (what, spoil) in spoils {
        let mut whole = receipt(4, 800, "clean");
        spoil(&mut whole);
        case.receipt(whole).await;
        assert_eq!(states(&case.look().await)[1], "open", "{what}");
    }
    case.receipt(receipt(4, 800, "clean")).await;
    let mut whole = receipt(4, 800, "findings");
    spoils[0].1(&mut whole);
    case.receipt(whole).await;
    assert_eq!(states(&case.look().await)[1], "open");
    assert_eq!(found(&case).len(), 1);
    // The next clean one passes it.
    case.receipt(receipt(4, 800, "clean")).await;
    assert_eq!(states(&case.look().await)[1], "done");
}

/// Findings of a revoked bridge are none either: what they held up goes by the receipt before.
#[tokio::test]
async fn findings_by_a_revoked_bridge_do_not_count() {
    let case = unreviewed().await;
    let mut other = receipt(4, 800, "clean");
    other["env"]["sender"] = json!("bridge.host-a");
    case.receipt(other).await;
    case.receipt(receipt(4, 800, "findings")).await;
    assert_eq!(states(&case.look().await)[1], "open");
    case.bench.revoked("{ identity = \"bridge.host-b\" }");
    assert_eq!(states(&case.look().await)[1], "done");
    assert_eq!(case.bench.reviews.taken().len(), 1);
}

/// Where the file cannot be read it is not known whom it revokes: no receipt counts, nothing
/// is asked for, and `status` and `health` say so. It is mended without a restart. What landed
/// on its review does not wait for it.
#[tokio::test]
async fn without_the_landers_settings_no_receipt_counts() {
    let case = unreviewed().await;
    case.receipt(receipt(4, 800, "clean")).await;
    let unit = case.bench.preparer();
    for bad in [
        "{ identity = \"bridge.host-b\", through_seq = 4.0 }",
        "{ identity = 4 }",
    ] {
        case.bench.revoked(bad);
        unit.advance_all().await;
        let run = case.bench.run("hgraph").await;
        assert_eq!(states(&run)[1], "open", "{bad}");
        let text = case.status().await;
        assert!(
            text.contains("not known which bridges the owner has revoked"),
            "{text}"
        );
        let checks = unit.checks();
        let check = checks.iter().find(|c| c.name == "landing").unwrap();
        assert_eq!(check.level, hgl_ai_kit::way::Level::Warn);
        assert_eq!(case.bench.reviews.taken().len(), 1);
    }
    case.bench.revoked("");
    unit.advance_all().await;
    assert_eq!(states(&case.bench.run("hgraph").await)[1], "done");
    // Also where every step had held.
    assert_eq!(states(&case.all_pass().await), DONE);
    std::fs::remove_file(case.bench.landing()).unwrap();
    assert_eq!(states(&case.look().await)[1], "open");

    let case = Case::new().await;
    std::fs::remove_file(case.bench.landing()).unwrap();
    assert_eq!(states(&case.prepare().await)[1], "done");
}

// --- The blockers ------------------------------------------------------------------------

#[tokio::test]
async fn an_open_blocker_holds_the_release() {
    let case = Case::new().await;
    case.open(700, "A key is lost", &["release-blocker"]);
    case.open(701, "P1 a map loses a key", &["bug"]);
    // Neither of these holds it.
    case.open(702, "P1 build the next thing", &["feature"]);
    case.open(703, "P2 a typo", &["bug"]);
    case.open(704, "P10 a typo", &["bug"]);
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(states(&run), ["done", "done", "open"]);
    // They are issues already.
    assert!(case.filed().is_empty());
    let text = case.status().await;
    assert!(
        text.contains("It is hgraph#700") && text.contains("It is hgraph#701"),
        "{text}"
    );
    assert!(!text.contains("702") && !text.contains("703") && !text.contains("704"));

    // A label is taken off, and a change lands beside it: the cut stays.
    case.bench.world.land("hgraph", "By hand", &[]);
    case.open(700, "A key is lost", &[]);
    case.issue("issue-labelled", 700, &[]).await;
    let run = case.look().await;
    assert_eq!(states(&run), ["done", "done", "open"]);
    assert!(!case.status().await.contains("hgraph#700"));
    // The other is closed by a landing: the cut moves there.
    let fix = case.fix(9, Some(701)).await;
    case.close(701).await;
    let run = case.look().await;
    assert_eq!(run["commit"], json!(fix));
    assert_eq!(states(&run)[0], "open");
}

/// #700 blocks the release, and all else is there at the cut.
async fn blocked() -> Case {
    let case = Case::new().await;
    case.open(700, "A key is lost", &["release-blocker"]);
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(states(&run), ["done", "done", "open"]);
    case
}

/// Its fix can have landed as another issue's task, which nothing records of it. The cut
/// moves to `main` as it is, and not only to the first landing.
#[tokio::test]
async fn a_blocker_that_is_closed_by_hand_moves_the_cut_to_the_newest_landing() {
    for more in [false, true] {
        let case = blocked().await;
        let mut newest = case.fix(4, Some(5)).await;
        if more {
            newest = case.fix(6, Some(7)).await;
        }
        assert_eq!(case.look().await["commit"], json!(case.first));
        case.close(700).await;
        let run = case.look().await;
        assert_eq!(run["commit"], json!(newest));
        assert_eq!(states(&run), ["open", "done", "done"]);
        let run = case.all_pass().await;
        assert_eq!((states(&run), &run["commit"]), (DONE, &json!(newest)));
    }
}

/// The lander's word is as good as before: the cut is at the landing that closed it, and one
/// that closed nothing after it is not in the cut.
#[tokio::test]
async fn a_blocker_that_a_landing_closed_moves_the_cut_to_that_landing() {
    let case = blocked().await;
    let fix = case.fix(4, Some(700)).await;
    case.fix(5, Some(6)).await;
    case.close(700).await;
    assert_eq!(case.look().await["commit"], json!(fix));
}

#[tokio::test]
async fn a_blocker_that_is_closed_when_nothing_landed_leaves_the_cut() {
    let case = blocked().await;
    case.close(700).await;
    let run = case.look().await;
    assert_eq!((states(&run), &run["commit"]), (DONE, &json!(case.first)));
}

/// It is still open and holds nothing now, by its title or by its labels: the cut stays, also
/// where something landed. To close it after that is no matter.
#[tokio::test]
async fn an_issue_that_is_no_blocker_any_more_leaves_the_cut() {
    for by_title in [true, false] {
        let case = Case::new().await;
        case.open(700, "P1 A key is lost", &["bug"]);
        case.open(701, "A map is slow", &["bug", "release-blocker"]);
        case.prepare().await;
        case.all_pass().await;
        case.fix(4, Some(5)).await;
        if by_title {
            case.retitle(700, "P2 A key is lost").await;
        } else {
            case.open(700, "P1 A key is lost", &[]);
            case.issue("issue-labelled", 700, &[]).await;
        }
        // This one was none by its title, so the label `bug` alone does not keep it one.
        case.open(701, "A map is slow", &["bug"]);
        case.issue("issue-labelled", 701, &["bug"]).await;
        let run = case.look().await;
        assert_eq!((states(&run), &run["commit"]), (DONE, &json!(case.first)));
        case.close(700).await;
        assert_eq!(case.look().await["commit"], json!(case.first));
    }
}

/// The forge's list says that a bug is open and no P1 now, before any event does: that is no
/// disappearance, and nothing waits for a word.
#[tokio::test]
async fn a_bug_that_the_list_shows_as_no_p1_any_more_leaves_the_cut() {
    let case = Case::new().await;
    case.open(700, "P1 A key is lost", &["bug"]);
    case.prepare().await;
    case.all_pass().await;
    case.fix(4, Some(5)).await;
    case.open(700, "P2 A key is lost", &["bug"]);
    let run = case.look().await;
    assert_eq!((states(&run), &run["commit"]), (DONE, &json!(case.first)));
}

/// It lost its P1 and was closed. The edit is told first, and by then the list does not have
/// it: that is not taken as open, so the closing still counts.
#[tokio::test]
async fn a_bug_that_was_demoted_and_closed_counts_as_closed_whatever_is_told_first() {
    let case = Case::new().await;
    case.open(700, "P1 A key is lost", &["bug"]);
    case.prepare().await;
    case.all_pass().await;
    let newest = case.fix(4, Some(5)).await;
    case.bench.board.lock().unwrap().open.clear();
    let title = "P2 A key is lost";
    case.says(json!({ "kind": "issue-edited", "number": 700, "title": title }))
        .await;
    let run = case.look().await;
    assert_eq!(run["commit"], json!(case.first));
    assert_eq!(states(&run)[2], "open");
    case.issue("issue-closed", 700, &[]).await;
    assert_eq!(case.look().await["commit"], json!(newest));
}

/// Both before the unit looked: it counts as closed.
#[tokio::test]
async fn a_blocker_that_lost_its_label_and_was_closed_at_once_counts_as_closed() {
    let case = blocked().await;
    let newest = case.fix(4, Some(5)).await;
    case.issue("issue-labelled", 700, &[]).await;
    case.close(700).await;
    assert_eq!(case.look().await["commit"], json!(newest));
}

/// An event that takes nothing off is no reason to let it go: a title that is edited while
/// the label is on, or another label. Its closing, which is told later, still counts.
#[tokio::test]
async fn an_edit_that_leaves_it_a_blocker_does_not_free_the_cut() {
    let case = Case::new().await;
    case.open(700, "A key is lost", &["release-blocker"]);
    case.open(701, "[P1] A map is slow", &["bug"]);
    case.prepare().await;
    case.all_pass().await;
    let newest = case.fix(4, Some(5)).await;
    case.retitle(700, "P3 A key is lost").await;
    case.issue("issue-labelled", 701, &["bug", "tooling"]).await;
    case.bench.board.lock().unwrap().open.clear();
    let run = case.look().await;
    assert_eq!(run["commit"], json!(case.first));
    assert_eq!(states(&run)[2], "open");
    case.issue("issue-closed", 700, &[]).await;
    assert_eq!(case.look().await["commit"], json!(newest));
}

/// The hub goes away between the two writes of a new cut, and something else lands before the
/// next look: the cut is the one that was chosen.
#[tokio::test]
async fn a_new_cut_that_was_chosen_is_kept_over_a_stop() {
    let case = blocked().await;
    let newest = case.fix(4, Some(5)).await;
    case.close(700).await;
    case.bench.bus.cut("doc.release.run.hgraph", 0);
    assert_eq!(case.look().await["commit"], json!(case.first));
    case.fix(6, Some(7)).await;
    assert_eq!(case.look().await["commit"], json!(newest));
}

/// The forge does not list it any more, and no event has said why. That is given its time,
/// and then it counts as closed.
#[tokio::test]
async fn a_blocker_that_is_gone_without_a_word_counts_as_closed_after_a_while() {
    let gone = |case: &Case| case.bench.board.lock().unwrap().open.clear();
    let case = blocked().await;
    let all = case.bench.run("hgraph").await;
    let fix = case.bench.world.land("hgraph", "Fix (#4)", &[]);
    gone(&case);
    let next = case.bench.preparer().advance_all().await;
    assert_eq!(next, case.bench.now() + Duration::minutes(15));
    assert_eq!(case.bench.run("hgraph").await, {
        let mut waits = all.clone();
        waits["steps"] = case.bench.run("hgraph").await["steps"].clone();
        waits
    });
    assert_eq!(states(&case.look().await), ["done", "done", "open"]);
    let text = case.status().await;
    let said = format!(
        "A blocker is not in the forge's list of open ones any more, and no event has said why. \
         The unit waits for that until {}",
        utc_stamp(next)
    );
    assert!(text.contains(&said), "{text}");
    assert!(!text.contains("is open"), "{text}");
    // The lander says: it was the change.
    case.landed(4, &fix, Some(700)).await;
    assert_eq!(case.look().await["commit"], json!(fix));

    // And here nobody says anything.
    let case = blocked().await;
    case.fix(4, Some(5)).await;
    gone(&case);
    assert_eq!(case.look().await["commit"], json!(case.first));
    let newest = case.fix(6, Some(7)).await;
    case.bench.clock.advance(Duration::minutes(15));
    assert_eq!(case.look().await["commit"], json!(newest));
}

/// A landing can come before the word does, so the disappearance is not forgotten where nothing
/// has landed yet.
#[tokio::test]
async fn a_blocker_that_is_gone_before_anything_landed_is_waited_for_too() {
    let case = blocked().await;
    case.bench.board.lock().unwrap().open.clear();
    assert_eq!(states(&case.look().await)[2], "open");
    let newest = case.fix(4, Some(5)).await;
    case.bench.clock.advance(Duration::minutes(15));
    assert_eq!(case.look().await["commit"], json!(newest));
    // And where nothing lands, the cut stays.
    let case = blocked().await;
    case.bench.board.lock().unwrap().open.clear();
    case.look().await;
    let run = case.unheard().await;
    assert_eq!((states(&run), &run["commit"]), (DONE, &json!(case.first)));
}

/// #4 closed it, and it was opened again and held the run. What mended it then is another
/// issue's task, so #4 does not answer for the closing by hand.
#[tokio::test]
async fn a_landing_that_closed_it_before_it_was_opened_again_does_not_answer_for_it() {
    let case = blocked().await;
    case.fix(4, Some(700)).await;
    case.close(700).await;
    case.open(700, "A key is lost", &["release-blocker"]);
    case.says(json!({ "kind": "issue-opened", "number": 700, "title": "A key is lost" }))
        .await;
    let run = case.look().await;
    assert_eq!(
        (states(&run)[2], &run["commit"]),
        ("open", &json!(case.first))
    );
    let bundle = case.fix(6, Some(5)).await;
    case.close(700).await;
    assert_eq!(case.look().await["commit"], json!(bundle));
}

/// The same where the lander's word on #4 comes only after the look that saw it open.
#[tokio::test]
async fn a_landing_that_is_heard_of_after_the_blocker_was_opened_again_does_not_answer_for_it() {
    let case = blocked().await;
    let first = case.bench.world.land("hgraph", "Fix (#4)", &[]);
    assert_eq!(states(&case.look().await)[2], "open");
    case.landed(4, &first, Some(700)).await;
    let bundle = case.fix(6, Some(5)).await;
    case.close(700).await;
    assert_eq!(case.look().await["commit"], json!(bundle));
}

/// And where no look saw it open again: only the forge's word says that it was.
#[tokio::test]
async fn a_blocker_that_was_opened_again_and_closed_between_two_looks_has_the_newest_landing() {
    let case = blocked().await;
    case.fix(4, Some(700)).await;
    case.close(700).await;
    case.issue("issue-opened", 700, &[]).await;
    let bundle = case.fix(6, Some(5)).await;
    case.close(700).await;
    assert_eq!(case.look().await["commit"], json!(bundle));
    // Once it was seen open, a landing after that answers for it as before.
    let case = blocked().await;
    case.issue("issue-opened", 700, &[]).await;
    case.look().await;
    let fix = case.fix(4, Some(700)).await;
    case.fix(5, Some(6)).await;
    case.close(700).await;
    assert_eq!(case.look().await["commit"], json!(fix));
}

/// The look that chooses a new cut sees another blocker for the first time. The unit stops
/// there, and by its next look that one was mended and closed: the cut has that mend too.
#[tokio::test]
async fn a_blocker_that_is_first_seen_with_a_new_cut_is_not_forgotten_over_a_stop() {
    let case = blocked().await;
    case.fix(4, Some(700)).await;
    case.close(700).await;
    case.open(701, "A map is lost", &["release-blocker"]);
    case.bench.bus.cut("doc.release.run.hgraph", 0);
    assert_eq!(case.look().await["commit"], json!(case.first));
    let second = case.fix(5, Some(701)).await;
    case.close(701).await;
    assert_eq!(case.look().await["commit"], json!(second));
}

#[tokio::test]
async fn a_label_that_the_repository_does_not_have_is_not_read_as_no_blocker() {
    let case = Case::new().await;
    let missing = |labels: &[&str]| {
        let labels = labels.iter().map(|l| (*l).to_owned()).collect();
        case.bench.board.lock().unwrap().no_label = labels;
    };
    missing(&["release-blocker"]);
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(states(&run), ["done", "done", "open"]);
    assert_eq!(run["stop"], Value::Null);
    let text = case.status().await;
    assert!(
        text.contains("the label `release-blocker` are not known"),
        "{text}"
    );
    // It waits, for as long as it takes, and does not stop.
    case.bench.clock.advance(Duration::days(2));
    assert_eq!(case.look().await["stop"], Value::Null);
    missing(&[]);
    let run = case.look().await;
    assert_eq!(states(&run), DONE);
}

// --- Going on ----------------------------------------------------------------------------

/// Two causes at once: a platform fails, and a blocker is opened while the proofs run. Both
/// are asked for, and the cut moves to the later of the two landings that mend them.
#[tokio::test]
async fn two_causes_at_once_are_both_asked_for_and_one_new_cut_has_both_mends() {
    let case = Case::new().await;
    let id = build(&case.prepare().await, "macos-arm64");
    fails(&case, &id).await;
    case.open(700, "[P1] A key is lost", &["bug"]);
    let run = case.look().await;
    assert_eq!(states(&run), ["open", "done", "open"]);
    assert_eq!(case.filed().len(), 1);
    let first = case.fix(4, Some(700)).await;
    let second = case.fix(5, Some(800)).await;
    case.close(700).await;
    case.close(800).await;
    case.bench.clock.advance(Duration::minutes(1));
    let run = case.look().await;
    assert_eq!(run["commit"], json!(second));
    assert_eq!(run["changes"][1]["commit"], json!(first));
    assert_eq!(states(&case.all_pass().await), DONE);
    assert_eq!(case.filed().len(), 1);
}

/// One of two causes is mended by a landing. The other's issue is open across the new cut, so
/// it is not filed again.
#[tokio::test]
async fn an_issue_that_is_open_across_a_new_cut_is_not_filed_again() {
    let case = Case::new().await;
    let run = case.prepare().await;
    fails(&case, &build(&run, "macos-arm64")).await;
    fails(&case, &build(&run, "linux-x86_64")).await;
    case.look().await;
    assert_eq!(case.filed().len(), 2);
    let fix = case.fix(4, Some(800)).await;
    case.close(800).await;
    case.bench.clock.advance(Duration::minutes(1));
    let run = case.look().await;
    assert_eq!(run["commit"], json!(fix));
    let left = if case.filed()[1].contains("macos") {
        "macos-arm64"
    } else {
        "linux-x86_64"
    };
    fails(&case, &build(&run, left)).await;
    let run = case.look().await;
    assert_eq!(row(&run, left)["state"], "failed");
    assert_eq!(case.filed().len(), 2);
}

/// A fix that lands while the proofs run is not in the cut by itself: the run stays at its
/// commit until the issue is closed by it, and what ran for the old cut counts no more.
#[tokio::test]
async fn a_fix_that_lands_while_the_proofs_run_gives_a_new_cut() {
    let case = Case::new().await;
    case.open(700, "A key is lost", &["release-blocker"]);
    let old = case.prepare().await;
    let id = build(&old, "linux-x86_64");
    case.fleet.built(&id, |_| {}).await;
    let fix = case.fix(4, Some(700)).await;
    assert_eq!(case.look().await["commit"], json!(case.first));
    case.close(700).await;
    case.bench.clock.advance(Duration::minutes(1));
    let run = case.look().await;
    assert_eq!(run["commit"], json!(fix));
    let new = build(&run, "linux-x86_64");
    assert_ne!(new, id);
    // The old build's tests end now.
    case.fleet.tested(&case.bench, &id, |_| {}).await;
    let run = case.look().await;
    assert_eq!(row(&run, "linux-x86_64")["state"], "open");
    assert_eq!(build(&run, "linux-x86_64"), new);
}

/// Where a file has the version and the cut is before the landing that raises it, the new cut
/// needs the next number, since that of the old one is behind the mend.
#[tokio::test]
async fn a_new_cut_before_a_version_landing_waits_for_the_next_one() {
    const REPO: &str = "hgl_jetbrains_plugin";
    let bench = Bench::new();
    bench.settings(SETTINGS);
    let world = &bench.world;
    let version = |v: &str| format!("pluginVersion={v}\n");
    let note = |v: &str| format!("docs/release-notes/{v}.md");
    let pin = (
        "tools/test-compiler.pin",
        "0123456789abcdef0123456789abcdef01234567",
    );
    world.push("hgl-compiler", pin.1);
    let (v3, v4, v5, v6) = (
        version("2026.12.3"),
        version("2026.12.4"),
        version("2026.12.5"),
        version("2026.12.6"),
    );
    let old = world.land(REPO, "Old (#1)", &[("gradle.properties", &v3), pin]);
    world.publish(REPO, "2026.12.3", &old, bench.now() - Duration::days(3));
    let cut = world.land(
        REPO,
        "Release 2026.12.4 (#2)",
        &[("gradle.properties", &v4), (&note("2026.12.4"), "New.\n")],
    );
    world.land(REPO, "Next (#3)", &[("gradle.properties", &v5)]);
    let _forge = bench.adaptor(None).await;
    let (fleet, _builder) = Fleet::start(&bench).await;
    let unit = bench.preparer();
    let seq = Cell::new(1);
    let lands = async |pr: u64, commit: &str, issue: Option<u64>| {
        let mut whole = landed(pr, commit, issue);
        whole["env"]["about"]["repo"] = json!(REPO);
        seq.set(seq.get() + 1);
        let msg = event(&bench, seq.get(), whole, "evt.lander.landed.v1");
        unit.landed(&msg).await.unwrap();
    };
    lands(2, &cut, None).await;
    let run = bench.prepare(REPO, "ask-1").await;
    assert_eq!(
        (&run["version"], &run["commit"]),
        (&json!("2026.12.4"), &json!(cut))
    );
    let id = build(&run, "linux-x86_64");
    let fail = |b: &mut Value| b["status"] = json!("fail");
    fleet.built(&id, fail).await;
    unit.advance_all().await;
    assert_eq!(bench.issues.all().len(), 1);

    let fix = world.land(REPO, "Fix (#4)", &[]);
    lands(4, &fix, Some(800)).await;
    let mut closed = example("forge/evt.forge.issue.v1.examples/ok/closed.json");
    closed["env"]["about"] = json!({ "repo": REPO });
    closed["body"]["number"] = json!(800);
    let closed = event(&bench, 9, closed, "evt.forge.issue.v1");
    unit.issue(REPO, &closed).await.unwrap();
    bench.clock.advance(Duration::minutes(1));
    unit.advance_all().await;
    unit.advance_all().await;
    // It asks an author for the next version, once.
    let run = bench.run(REPO).await;
    assert_eq!(
        (&run["version"], &run["commit"]),
        (&json!("2026.12.5"), &Value::Null)
    );
    assert_eq!(run["issue"], 801);
    assert_eq!(bench.issues.all().len(), 2);
    let noted = world.land(REPO, "Note (#5)", &[(&note("2026.12.5"), "Mended.\n")]);
    lands(5, &noted, None).await;
    let raised = world.land(REPO, "Next (#6)", &[("gradle.properties", &v6)]);
    lands(6, &raised, None).await;
    unit.advance_all().await;
    let run = bench.run(REPO).await;
    assert_eq!(
        (&run["version"], &run["commit"]),
        (&json!("2026.12.5"), &json!(noted))
    );
    assert_eq!(
        fleet.asked.lock().unwrap().last().unwrap()["head"],
        json!(noted)
    );
}

/// A whole run with a failure, its fix, a missing review and a blocker, with the hub going
/// away at each write of the unit in turn, and a new start of the unit after that.
#[tokio::test]
async fn a_run_that_is_stopped_after_any_write_goes_on_and_does_nothing_twice() {
    const KEYS: [&str; 3] = [
        "doc.release.run.hgraph",
        "doc.release.waits.hgraph",
        "doc.release.landing.hgraph.4",
    ];
    let whole = |cut: Option<(&'static str, usize)>| async move {
        let case = Case::new().await;
        case.open(700, "A key is lost", &["release-blocker"]);
        if let Some((key, after)) = cut {
            case.bench.bus.cut(key, after);
        }
        // Each look is made again after a restart; without a cut that finds nothing to do.
        let look = async || {
            for _ in 0..2 {
                let unit = case.bench.preparer();
                match unit.start("hgraph", "ask-1", None).await {
                    Ok(started) => assert_eq!(started, Started::Yes),
                    Err(e) => assert!(e.is::<HubError>(), "{e:#}"),
                }
                unit.advance_all().await;
            }
            case.bench.run("hgraph").await
        };
        let close = async |number: u64| {
            case.bench.board.lock().unwrap().open.remove(&number);
            let closed_at = case.time();
            let body = json!({
                "kind": "issue-closed", "number": number, "closed_at": closed_at,
            });
            let msg = case.told(body);
            // The hub gives an event again that was not taken.
            if case.bench.preparer().issue("hgraph", &msg).await.is_err() {
                case.bench.preparer().issue("hgraph", &msg).await.unwrap();
            }
        };
        let run = look().await;
        fails(&case, &build(&run, "linux-x86_64")).await;
        look().await;
        assert_eq!(case.filed().len(), 1, "{cut:?}");
        let subject = "By hand (#4)";
        case.bench.world.land("hgraph", subject, &[]);
        let fix = case.fix(5, Some(800)).await;
        close(800).await;
        close(700).await;
        case.bench.clock.advance(Duration::minutes(1));
        let run = look().await;
        assert_eq!(run["commit"], json!(fix), "{cut:?}");
        // The review of #4, once the lander has had its time.
        case.bench.clock.advance(Duration::minutes(15));
        look().await;
        assert_eq!(case.filed().len(), 2, "{cut:?}");
        let by_hand = run["changes"][1]["commit"].as_str().unwrap().to_owned();
        case.landed(4, &by_hand, None).await;
        case.windows(&fix, "success", "windows-check");
        for platform in ["linux-x86_64", "macos-arm64"] {
            case.fleet.pass(&case.bench, &build(&run, platform)).await;
        }
        let run = look().await;
        assert_eq!(states(&run), DONE, "{cut:?}");
        assert_eq!(case.filed().len(), 2, "{cut:?}");
        // Each build is one, however often it was asked for.
        let asked = case.fleet.asked.lock().unwrap().clone();
        let ids: std::collections::BTreeSet<_> =
            asked.iter().map(|b| b["id"].to_string()).collect();
        assert_eq!(ids.len(), 4, "{cut:?}");
        let writes = case.bench.bus.writes();
        let count = |key: &str| writes.iter().filter(|w| w.name == key).count();
        (run, KEYS.map(count))
    };
    let (expected, writes) = whole(None).await;
    assert!(writes[..2].iter().all(|n| *n >= 5), "{writes:?}");
    // The issue of the review before and after it is filed, and then the landing.
    assert_eq!(writes[2], 3);
    for (key, writes) in KEYS.into_iter().zip(writes) {
        for after in 0..writes {
            let (run, _) = whole(Some((key, after))).await;
            assert_eq!(run, expected, "{key} {after}");
        }
    }
}

/// The same for a failure whose issue is closed without a change.
#[tokio::test]
async fn a_second_attempt_that_is_cut_off_anywhere_is_one_attempt() {
    const KEYS: [&str; 2] = ["doc.release.run.hgraph", "doc.release.waits.hgraph"];
    let whole = |cut: Option<(&'static str, usize)>| async move {
        let case = Case::new().await;
        let id = build(&case.prepare().await, "linux-x86_64");
        fails(&case, &id).await;
        case.look().await;
        case.bench.clock.advance(Duration::minutes(1));
        case.close(800).await;
        let before = case.bench.bus.writes().len();
        if let Some((key, after)) = cut {
            case.bench.bus.cut(key, after);
        }
        case.look().await;
        let run = case.look().await;
        assert_eq!(row(&run, "linux-x86_64")["state"], "open", "{cut:?}");
        assert_eq!((case.filed().len(), case.asked()), (1, 3), "{cut:?}");
        let writes = case.bench.bus.writes().split_off(before);
        let count = |key: &str| writes.iter().filter(|w| w.name == key).count();
        (run, KEYS.map(count))
    };
    let (expected, writes) = whole(None).await;
    // What the forge said of the issue is taken first, and then what the look finds.
    assert_eq!(writes, [1, 2]);
    for (key, writes) in KEYS.into_iter().zip(writes) {
        for after in 0..writes {
            let (run, _) = whole(Some((key, after))).await;
            assert_eq!(run, expected, "{key} {after}");
        }
    }
}

/// Every check held with `approval = none`: the run enters `publishing` with `approval` `none`
/// and `recheck` done. Without a publisher it goes no further, and `status` says so.
#[tokio::test]
async fn a_run_that_is_proven_names_the_way_to_its_release() {
    let case = Case::new().await;
    case.prepare().await;
    let run = case.all_pass().await;
    assert_eq!(states(&run), DONE);
    assert_eq!(run["state"], "publishing");
    assert_eq!(run["approval"], "none");
    assert_eq!(step(&run, "recheck")["state"], "done");
    let text = case.status().await;
    let shown = "stop at tag: Every check held at ";
    assert!(text.contains(shown), "{text}");
    case.unheard().await;
    assert_eq!(case.bench.causes(), ["not_served tag"]);
}

/// After every check held (and before the tag), a blocker is opened, the tests of a proof are
/// replaced, or somebody whom `status_by` does not name sets the commit status. The recheck
/// catches each one and takes the run back to `preparing` with the failing step open.
#[tokio::test]
async fn a_proven_run_rechecks_when_proofs_or_blockers_change_before_the_tag() {
    for since in ["label", "title", "tests", "status"] {
        let case = Case::new().await;
        case.prepare().await;
        case.bench.clock.advance(Duration::minutes(2));
        let run = case.all_pass().await;
        assert_eq!(states(&run), DONE);
        assert_eq!(run["state"], "publishing");
        case.bench.clock.advance(Duration::minutes(1));
        let opened = async |title: &str, label: &str| {
            case.open(700, title, &[label]);
            case.says(json!({
                "kind": "issue-labelled", "number": 700, "title": title, "names": [label],
            }))
            .await;
        };
        match since {
            "label" => opened("A key is lost", "release-blocker").await,
            "title" => opened("[P1] A key is lost", "bug").await,
            "tests" => {
                let tests = row(&run, "linux-x86_64")["run"].as_str().unwrap();
                let by = json!({ "by": "20261224-060000-0000ff", "override": "fresh" });
                let replaced = |run: &mut Value| run["replaced"] = by;
                case.fleet.change_run(tests, replaced).await;
            }
            _ => case.windows(&case.first, "success", "somebody"),
        }
        let run = case.look().await;
        assert_eq!(run["state"], "preparing", "{since}: {run}");
        assert!(run.get("approval").is_none(), "{since}: {run}");
        match since {
            "label" | "title" => assert_eq!(states(&run)[2], "open", "{since}: {run}"),
            _ => assert_eq!(states(&run)[0], "open", "{since}: {run}"),
        }
    }
}

/// The reviews are looked at again while a failed rehearsal waits: its issue stays the one.
#[tokio::test]
async fn a_failed_rehearsal_keeps_its_issue_while_the_checks_are_looked_at() {
    let case = Case::new().await;
    case.bench.world.rehearsals("hgraph", |r| {
        (r.there, r.ends) = (false, Some("failure"));
    });
    case.prepare().await;
    assert_eq!(states(&case.all_pass().await), DONE);
    case.look().await;
    let title = "Release 0.9.42: the rehearsal on GitHub failed";
    assert_eq!(case.filed(), [title]);
    let open = json!({ "name": "reviews", "state": "open", "at": "20261224T060000Z" });
    let again = |run: &mut Value| {
        let steps = run["steps"].as_array_mut().unwrap();
        *steps.iter_mut().find(|s| s["name"] == "reviews").unwrap() = open;
    };
    case.bench.change("hgraph", again).await;
    let run = case.look().await;
    assert_eq!(states(&run), DONE);
    assert_eq!(step(&run, "rehearsal")["state"], "open");
    assert_eq!(case.filed(), [title]);
    assert!(case.bench.issues.comments().is_empty());
}

/// Change a document of the unit as nothing in it would.
async fn damage(case: &Case, key: &str, spoil: impl FnOnce(&mut Value)) {
    let unit = case.bench.unit();
    let old = unit.doc_get(key).await.unwrap().unwrap();
    let mut bad = old.value;
    spoil(&mut bad);
    unit.doc_update(key, bad, old.revision).await.unwrap();
}

async fn end(case: &Case, run: &str) {
    let asked = Asked {
        id: &format!("end-{run}"),
        repo: "hgraph",
        run: Some(run),
        version: None,
        reason: None,
        act: Act::Withdraw,
    };
    let went = case.bench.preparer().act(&asked).await.unwrap();
    assert_eq!(went, Started::Yes);
}

/// What the run waits for cannot be read. The run stops with the command that ends it, and the
/// next one begins without what is lost and goes on.
#[tokio::test]
async fn waits_that_cannot_be_read_stop_only_their_run() {
    let key = "doc.release.waits.hgraph";
    let case = Case::new().await;
    case.prepare().await;
    damage(&case, key, |waits| *waits = json!({ "run": 1 })).await;
    let stop = case.look().await["stop"].take();
    assert_eq!(stop["command"], "hgl-ai release withdraw hgraph", "{stop}");
    assert!(stop["reason"].as_str().unwrap().contains(key), "{stop}");
    end(&case, "ask-1").await;
    let next = case.bench.prepare("hgraph", "ask-2").await;
    assert!(next["stop"].is_null(), "{next}");
    assert_eq!(next["proofs"].as_array().unwrap().len(), 3, "{next}");
}

/// What is known of a landing that passed cannot be read once all three steps held. The run
/// stops at once and says so: waiting does not mend it.
#[tokio::test]
async fn a_proven_run_stops_where_a_review_cannot_be_read() {
    const ROW: &str = "doc.release.landing.hgraph.3";
    let case = Case::new().await;
    case.prepare().await;
    assert_eq!(states(&case.all_pass().await), DONE);
    damage(&case, ROW, |row| *row = json!({ "landed": 1 })).await;
    let stop = case.look().await["stop"].take();
    assert_eq!(stop["step"], "reviews", "{stop}");
    assert_eq!(stop["command"], "hgl-ai release withdraw hgraph", "{stop}");
    let reason = stop["reason"].as_str().unwrap();
    assert!(reason.contains(ROW), "{reason}");
    let mut last = 0;
    for command in [
        "withdraw hgraph",
        "override review-renew hgraph 3 --at ",
        "prepare hgraph",
    ] {
        let at = reason.find(&format!("`hgl-ai release {command}")).unwrap();
        assert!(at > last, "{reason}");
        last = at;
    }
}

/// A row that cannot be read is refused whole, whatever part was damaged. No receipt for its
/// landing counts, not in this run and not in the next, and the row stays as it is.
#[tokio::test]
async fn a_landing_whose_row_cannot_be_read_does_not_pass() {
    let answer = |request: u64| answers(receipt(4, 800, "clean"), request);
    let spoils: [fn(&mut Value); 3] = [
        |row| row["asked"] = json!({ "issue": 12 }),
        |row| row["closing"] = json!(1),
        |row| row["verdicts"][0]["checkout"] = json!("4000"),
    ];
    for (n, spoil) in spoils.into_iter().enumerate() {
        let case = unreviewed().await;
        case.receipt(answer(4000)).await;
        let place = case.seq.get().to_string();
        case.bench.revoked(&HOST_B.replace("SEQ", &place));
        damage(&case, ROW, spoil).await;
        let bad = landing(&case).await;
        for next in [true, false] {
            for whole in [answer(4000), answer(4001), receipt(4, 12, "clean")] {
                let msg = case.event(whole, "evt.roles.receipt.v2");
                let went = case.bench.preparer().receipt(&msg).await;
                assert!(went.unwrap_err().to_string().contains(ROW), "{n}");
            }
            let run = case.look().await;
            assert_eq!(step(&run, "reviews")["state"], "stopped", "{n}: {run}");
            let why = run["stop"]["reason"].as_str().unwrap();
            assert!(why.contains(ROW), "{n}: {why}");
            assert_eq!(landing(&case).await, bad, "{n}");
            if next {
                end(&case, "ask-1").await;
                case.bench.prepare("hgraph", "ask-2").await;
            }
        }
    }
}

// --- Past a row that cannot be read (hgl-ai#5029) --------------------------------------------

const ROW: &str = "doc.release.landing.hgraph.4";

/// The service takes these events, each from the unit that may send it, and stops again.
async fn deliver(case: &Case, events: Vec<(&str, Value)>) {
    let mut running = case.bench.start().await;
    let mut ids = Vec::new();
    for (who, whole) in events {
        case.seq.set(case.seq.get() + 1);
        let id = format!("told-{}", case.seq.get());
        publish(&case.bench, who, &id, whole).await;
        ids.push(id);
    }
    let all = running.wait(|s| ids.iter().all(|id| s.handled.iter().any(|h| h.1 == *id)));
    let all = all.await;
    let done = all.handled.iter().all(|h| h.2 == Handled::Done);
    assert!(done, "{all:?}");
    running.stop().await.unwrap();
}

/// The operator types the command, and the service answers it.
async fn typed(case: &Case, command: &str) -> anyhow::Result<Done> {
    let running = case.bench.start().await;
    let operator = case.bench.bus.connect("operator");
    let words: Vec<_> = command.split(' ').skip(3).collect();
    let went = way::send(&operator, &way::parse(&words).unwrap()).await;
    running.stop().await.unwrap();
    went
}

/// The commands that the stop of a run gives for the rows that it names.
fn renewals(run: &Value) -> Vec<String> {
    let reason = run["stop"]["reason"].as_str().unwrap();
    let commands = reason.split('`').filter(|w| w.contains(" review-renew "));
    commands.map(str::to_owned).collect()
}

/// Each part of a row, and what it is damaged to.
fn spoils() -> Vec<(String, Value)> {
    let parts = |of: &str, keys: &[&str], value: Value| {
        let part = |key: &&str| (format!("{of}/{key}"), value.clone());
        keys.iter().map(part).collect::<Vec<_>>()
    };
    let whole = [
        "landed",
        "verdicts",
        "asked",
        "filing",
        "closing",
        "decisions",
        "request",
        "renewed",
    ];
    let receipt = [
        "seq", "head", "issue", "clean", "by", "checkout", "at", "words", "declined",
    ];
    let request = [
        "id", "issue", "head", "base", "findings", "closing", "after", "tried",
    ];
    [
        // As the examples of the issue have them.
        vec![
            ("/asked".into(), json!({ "issue": 12 })),
            ("/verdicts/0/checkout".into(), json!("4000")),
        ],
        parts("", &whole, json!(1)),
        parts("/verdicts/0", &receipt, json!({})),
        parts("/asked", &["commit", "issue", "head"], json!({})),
        parts("/request", &request, json!({})),
    ]
    .concat()
}

fn spoil(row: &mut Value, at: &str, value: &Value) {
    let (of, key) = at.rsplit_once('/').unwrap();
    row.pointer_mut(of).unwrap()[key] = value.clone();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lost {
    /// A clean receipt for another task, from before the landing.
    AnothersClean,
    /// Findings that came after the clean one, while the row could not be read.
    Findings,
    /// That the clean one was revoked with its bridge, and comes again as a copy.
    Revoked,
}

/// The three examples of the issue, with the damage at each part of the row in turn, through the
/// service. The run stops at once and names the way. After that no receipt from before passes the
/// landing, nor does the lander's word, but one for the new issue does.
#[tokio::test]
async fn a_row_that_was_replaced_is_passed_by_a_receipt_for_its_new_issue_alone() {
    const BRIDGE: &str = "bridge.host-a";
    let clean = |issue: u64, request: u64| {
        let whole = answers(receipt(4, issue, "clean"), request);
        (BRIDGE, whole)
    };
    for lost in [Lost::AnothersClean, Lost::Findings, Lost::Revoked] {
        for (at, value) in spoils() {
            let of = format!("{lost:?} {at}");
            let case = Case::new().await;
            if lost == Lost::AnothersClean {
                deliver(&case, vec![clean(12, 4000)]).await;
            }
            let commit = case.bench.world.land("hgraph", "Change (#4)", &[]);
            case.bench.world.merged("hgraph", &head(4));
            case.prepare().await;
            case.unheard().await;
            assert_eq!(case.reviews().len(), 1, "{of}");
            if lost != Lost::AnothersClean {
                deliver(&case, vec![clean(800, 4000)]).await;
            }
            if lost == Lost::Revoked {
                let place = landing(&case).await["verdicts"][0]["seq"].take();
                let row = format!("{{ identity = \"{BRIDGE}\", through_seq = {place} }}");
                case.bench.revoked(&row);
            }
            damage(&case, ROW, |row| spoil(row, &at, &value)).await;
            let bad = landing(&case).await;
            let old = || {
                let found = (BRIDGE, receipt(4, 800, "findings"));
                vec![found, clean(800, 4000), clean(800, 4001), clean(12, 4002)]
            };
            deliver(&case, old()).await;
            assert_eq!(landing(&case).await, bad, "{of}");
            let run = case.look().await;
            let stop = &run["stop"];
            assert_eq!(stop["step"], "reviews", "{of}: {run}");
            assert_eq!(stop["command"], "hgl-ai release withdraw hgraph", "{of}");
            let commands = renewals(&run);
            assert_eq!(commands.len(), 1, "{of}: {stop}");
            assert!(case.status().await.contains(&commands[0]), "{of}");

            end(&case, "ask-1").await;
            let done = typed(&case, &commands[0]).await.unwrap();
            let aside = json!(["the review that hgraph#800 asked for"]);
            assert_eq!(done.value["set_aside"], aside, "{of}");
            assert!(done.text.contains("hgraph#800"), "{of}: {}", done.text);
            let row = landing(&case).await;
            assert!(row["renewed"].is_string(), "{of}: {row}");
            assert_eq!(row.as_object().unwrap().len(), 1, "{of}: {row}");

            let run = case.bench.prepare("hgraph", "ask-2").await;
            assert_eq!(states(&run)[1], "open", "{of}");
            assert_eq!(case.reviews().len(), 2, "{of}");
            let mut again = old();
            again.push(("lander", landed(4, &commit, None)));
            for event in again {
                deliver(&case, vec![event]).await;
                let run = case.look().await;
                assert!(run["stop"].is_null(), "{of}: {run}");
                assert_eq!(states(&run)[1], "open", "{of}");
            }
            assert_eq!(case.reviews().len(), 2, "{of}");
            deliver(&case, vec![clean(801, 5000)]).await;
            assert_eq!(states(&case.look().await)[1], "done", "{of}");
        }
    }
}

/// The hub goes away at each write of the request in turn, the kit's too: it is done once, and
/// says which issue it set aside however far the first try came.
#[tokio::test]
async fn a_renewal_that_is_cut_off_at_any_write_is_done_once() {
    const RECORD: &str = "doc.release.renewed.renew-1";
    const INDEX: &str = "doc.release.asked.hgraph.800";
    for (name, after) in [
        ("doc.release.override-claim.renew-1", 0),
        (RECORD, 0),
        ("aside", 0),
        (INDEX, 0),
        (ROW, 0),
        (RECORD, 1),
        ("doc.release.override.renew-1", 0),
    ] {
        let case = unreviewed().await;
        damage(&case, ROW, |row| row["closing"] = json!(1)).await;
        let run = case.look().await;
        end(&case, "ask-1").await;
        let (bench, unit) = (&case.bench, case.bench.unit());
        let old = unit.doc_get(ROW).await.unwrap().unwrap();
        let aside = format!("doc.release.aside.hgraph.4.{}", old.revision);
        let before = bench.bus.writes().len();
        bench
            .bus
            .cut(if name == "aside" { &aside } else { name }, after);
        let command = format!("{} --id renew-1", renewals(&run)[0]);
        let words: Vec<_> = command.split(' ').skip(3).collect();
        let order = way::parse(&words).unwrap();
        let operator = bench.bus.connect("operator");
        let serve = async {
            loop {
                let mut running = bench.start().await;
                let past = |s: &Status| !s.answered.is_empty() || !s.deferred.is_empty();
                let status = running.wait(past).await;
                if status.answered.is_empty() && !status.deferred.is_empty() {
                    bench.clock.advance(Duration::seconds(30));
                    running.wait(|s| !s.answered.is_empty()).await;
                }
                if !running.status().answered.is_empty() {
                    return running;
                }
            }
        };
        let (done, running) = tokio::join!(way::send(&operator, &order), serve);
        running.stop().await.unwrap();
        let set = json!(["the review that hgraph#800 asked for"]);
        assert_eq!(done.unwrap().value["set_aside"], set, "{name} {after}");
        let row = json!({ "renewed": "renew-1" });
        assert_eq!(landing(&case).await, row, "{name} {after}");
        let kept = unit.doc_get(&aside).await.unwrap().unwrap();
        assert_eq!(kept.value, old.value, "{name} {after}");
        assert!(unit.doc_get(INDEX).await.unwrap().is_none());
        let writes = bench.bus.writes().split_off(before);
        let rows = writes.iter().filter(|w| w.name == ROW).count();
        assert_eq!(rows, 1, "{name} {after}");
        bench.prepare("hgraph", "ask-2").await;
        assert_eq!(case.reviews().len(), 2, "{name} {after}");
        assert_eq!(landing(&case).await["asked"]["issue"], 801);
    }
}

/// Only a row that cannot be read is replaced, at the revision that the operator read, and with
/// no run open. Nothing is changed where it is refused.
#[tokio::test]
async fn a_renewal_is_refused_where_it_is_not_for_that_row() {
    let case = unreviewed().await;
    let unit = case.bench.unit();
    let at = async |key: &str| unit.doc_get(key).await.unwrap().unwrap().revision;
    damage(&case, ROW, |row| row["closing"] = json!(1)).await;
    let bad = landing(&case).await;
    let now = at(ROW).await;
    let refused = async |repo: &str, row: &str, at: Revision| {
        let command = way::renewing(repo, row, at);
        typed(&case, &command).await.unwrap_err().to_string()
    };
    let why = refused("hgraph", "4", now).await;
    assert!(why.contains("`hgl-ai release withdraw hgraph`"), "{why}");
    case.look().await;
    end(&case, "ask-1").await;
    let good = at("doc.release.landing.hgraph.3").await;
    let command = way::renewing("hgraph", "4", now);
    for (repo, row, at, said) in [
        ("hgraph", "4", Revision(now.0 + 100), &*command),
        ("hgraph", "3", good, "can be read"),
        ("hgraph", "44", now, "has no row 44"),
        ("hgl_spec", "4", now, "only synced"),
    ] {
        let why = refused(repo, row, at).await;
        assert!(why.contains(said), "{why}");
    }
    assert_eq!(landing(&case).await, bad);
    assert_eq!(at(ROW).await, now);
    typed(&case, &command).await.unwrap();
    // The same command again is another request.
    let why = refused("hgraph", "4", now).await;
    assert!(why.contains("can be read"), "{why}");
}

/// What becomes of the old issue changes nothing in the new row. That one can be damaged too, and
/// is replaced in the same way.
#[tokio::test]
async fn a_row_that_is_damaged_again_is_replaced_again() {
    let case = unreviewed().await;
    for (n, issue) in [(1, 800), (2, 801)] {
        damage(&case, ROW, |row| row["asked"] = json!({ "issue": 12 })).await;
        let run = case.look().await;
        end(&case, &format!("ask-{n}")).await;
        let done = typed(&case, &renewals(&run)[0]).await.unwrap();
        let old = json!([format!("the review that hgraph#{issue} asked for")]);
        assert_eq!(done.value["set_aside"], old);
        case.bench
            .prepare("hgraph", &format!("ask-{}", n + 1))
            .await;
        let row = landing(&case).await;
        assert_eq!(row["asked"]["issue"], issue + 1);
        case.close(issue).await;
        case.decided("closed", &format!("ended-{n}")).await;
        assert_eq!(landing(&case).await, row);
        case.receipt(receipt(4, issue, "clean")).await;
        assert_eq!(states(&case.look().await)[1], "open");
    }
    case.receipt(receipt(4, 802, "clean")).await;
    assert_eq!(states(&case.look().await)[1], "done");
    assert_eq!(case.reviews().len(), 3);
}

/// Without a pull request, or a second parent, no receipt can name what landed. The new issue
/// says so, and no review is asked for.
#[tokio::test]
async fn a_replaced_row_of_a_landing_that_no_receipt_can_name_stays_open() {
    for subject in ["Change (#4)", "With no number"] {
        let case = Case::new().await;
        let commit = case.bench.world.land("hgraph", subject, &[]);
        case.prepare().await;
        case.unheard().await;
        let row = if subject.contains('#') { "4" } else { &commit };
        let key = format!("doc.release.landing.hgraph.{row}");
        damage(&case, &key, |row| row["asked"] = json!(1)).await;
        let run = case.look().await;
        assert!(renewals(&run)[0].contains(&format!(" {row} --at ")));
        end(&case, "ask-1").await;
        typed(&case, &renewals(&run)[0]).await.unwrap();
        let run = case.bench.prepare("hgraph", "ask-2").await;
        assert_eq!(states(&run)[1], "open");
        let filed = case.bench.issues.all();
        assert_eq!(filed.len(), 2, "{subject}");
        let body = filed[1]["body"].as_str().unwrap();
        assert!(body.contains("release override publish"), "{body}");
        assert!(case.bench.reviews.taken().is_empty(), "{subject}");
    }
}

/// Two merges have the number of one pull request, and neither row can be read. The stop names
/// both, the second by its commit, and each gets an issue of its own.
#[tokio::test]
async fn each_row_that_cannot_be_read_is_named_and_replaced() {
    let case = Case::new().await;
    let mut commits = Vec::new();
    for (subject, number) in [("Import (#4)", 4), ("Follow-up (#4)", 5)] {
        commits.push(case.bench.world.land("hgraph", subject, &[]));
        case.bench.world.merged("hgraph", &head(number));
    }
    case.prepare().await;
    case.unheard().await;
    let separate = format!("{ROW}.{}", commits[1]);
    for key in [ROW, &separate] {
        damage(&case, key, |row| row["request"] = json!(1)).await;
    }
    let run = case.look().await;
    let commands = renewals(&run);
    assert_eq!(commands.len(), 2, "{run}");
    assert!(commands[0].contains(" hgraph 4 --at "), "{commands:?}");
    let second = format!(" hgraph {} --at ", commits[1]);
    assert!(commands[1].contains(&second), "{commands:?}");
    end(&case, "ask-1").await;
    for command in &commands {
        typed(&case, command).await.unwrap();
    }
    case.bench.prepare("hgraph", "ask-2").await;
    assert_eq!(case.reviews().len(), 4);
    let requests = case.bench.reviews.taken();
    assert_eq!(requests.len(), 4);
    for (_, about, _) in &requests {
        assert_eq!(states(&case.look().await)[1], "open");
        let mut answer = receipt(4, about["issue"].as_u64().unwrap(), "clean");
        answer["env"]["about"]["head"] = about["head"].clone();
        answer["body"]["head"] = about["head"].clone();
        case.receipt(answer).await;
    }
    assert_eq!(states(&case.look().await)[1], "done");
}

/// One row that cannot be read keeps none of the later ones, and stays itself.
#[tokio::test]
async fn a_row_that_cannot_be_read_does_not_end_the_pruning() {
    let case = Case::new().await;
    for pr in [40, 41] {
        case.receipt(receipt(pr, 12, "clean")).await;
    }
    let bad = "doc.release.landing.hgraph.40";
    damage(&case, bad, |row| row["verdicts"] = json!(1)).await;
    case.bench.clock.advance(Duration::days(31));
    // It is of no landing of the run, so it holds none up.
    assert!(case.prepare().await["stop"].is_null());
    let rows = case.bench.unit().doc_keys("doc.release.landing.").await;
    assert_eq!(rows.unwrap(), ["doc.release.landing.hgraph.3", bad]);
}

/// What a proven run waits for cannot be read: neither `status` nor an alert says that every
/// check held. The run stops with `withdraw` (no tag was made yet).
#[tokio::test]
async fn a_proven_run_whose_waits_cannot_be_read_is_not_called_ready() {
    let case = Case::new().await;
    case.bench
        .settings(&format!("stop_wait = \"1m\"\n{SETTINGS}"));
    case.prepare().await;
    assert_eq!(states(&case.all_pass().await), DONE);
    let key = "doc.release.waits.hgraph";
    let unit = case.bench.unit();
    let good = unit.doc_get(key).await.unwrap().unwrap();
    let bad = json!({ "run": 1 });
    unit.doc_update(key, bad, good.revision).await.unwrap();
    for _ in 0..2 {
        case.look().await;
        case.bench.clock.advance(Duration::minutes(2));
    }
    let command = "hgl-ai release withdraw hgraph";
    assert_eq!(case.bench.causes(), ["stopped"]);
    assert_eq!(case.bench.alerts()[0].2["command"], command);
    let operator = case.bench.bus.connect("operator");
    let shown = status::status(&operator, &case.bench.list, &Ok(Vec::new())).await;
    let shown = shown.unwrap_err();
    let shown: &WithValue = shown.downcast_ref().unwrap();
    let text = &shown.text;
    assert!(text.contains(&format!("    {command}\n")), "{text}");
    assert!(text.contains(key), "{text}");
    assert!(!text.contains("Every check held"), "{text}");
    let stops = shown.value["releases"][0]["stops"].as_array().unwrap();
    assert_eq!(stops.len(), 1, "{stops:?}");
    assert_eq!(stops[0]["step"], "recheck");
}

/// A run that is over leaves rows behind. The next one takes away what is out, and what never
/// landed and is old.
#[tokio::test]
async fn the_rows_of_what_is_out_are_taken_away() {
    let case = Case::new().await;
    case.receipt(receipt(40, 12, "clean")).await;
    let rows = async || {
        let unit = case.bench.unit();
        unit.doc_keys("doc.release.landing.").await.unwrap()
    };
    case.bench.clock.advance(Duration::days(31));
    case.receipt(receipt(41, 12, "clean")).await;
    assert_eq!(rows().await.len(), 3);
    let at = case.bench.now();
    case.bench
        .world
        .publish("hgraph", "0.9.42", &case.first, at);
    case.fix(5, None).await;
    case.prepare().await;
    assert_eq!(
        rows().await,
        [
            "doc.release.landing.hgraph.41",
            "doc.release.landing.hgraph.5"
        ]
    );
}

/// A run, or its waits, that cannot be read holds no message: what the forge says is passed by,
/// and what comes after it is taken.
#[tokio::test]
async fn an_event_for_a_run_that_cannot_be_read_is_passed_by() {
    for key in ["doc.release.run.hgraph", "doc.release.waits.hgraph"] {
        let case = Case::new().await;
        case.open(700, "A key is lost", &["release-blocker"]);
        case.prepare().await;
        let bench = &case.bench;
        let unit = bench.unit();
        let old = unit.doc_get(key).await.unwrap().unwrap();
        let bad = json!({ "run": 1 });
        unit.doc_update(key, bad, old.revision).await.unwrap();
        let mut running = bench.start().await;
        for (id, number) in [("closed-1", 700), ("closed-2", 701)] {
            let body = json!({
                "kind": "issue-closed", "number": number, "closed_at": "2026-12-24T06:00:00Z",
            });
            let mut draft = Draft::new("evt.forge.issue", body).id(id);
            draft.about = serde_json::from_value(json!({ "repo": "hgraph" })).unwrap();
            bench.bus.connect("forge").publish(draft).await.unwrap();
        }
        let done = running.wait(|s| s.handled.iter().any(|h| h.1 == "closed-2"));
        let done = done.await;
        assert!(
            done.handled.iter().all(|h| h.2 == Handled::Done),
            "{key}: {done:?}"
        );
    }
}

/// The prefix of the rows of the landings, and what the forge said of issues.
const ROWS: &str = "doc.release.landing.hgraph.";
const HEARD: &str = "doc.release.heard.hgraph";

/// The hub keeps a look from its end, so the run cannot say it. `health` and `status` do, since
/// the first such look, until one went well.
#[tokio::test]
async fn a_look_that_the_hub_holds_up_is_told_until_one_goes_well() {
    let case = Case::new().await;
    case.prepare().await;
    let unit = case.bench.preparer();
    let check = || {
        let mut checks = unit.checks().into_iter();
        checks.find(|c| c.name == "run-hgraph")
    };
    unit.advance_all().await;
    assert!(check().is_none());
    let since = utc_stamp(case.bench.now());
    for _ in 0..2 {
        case.bench.bus.cut(&format!("newest:{ROWS}"), 0);
        let next = unit.advance_all().await;
        assert_eq!(next, case.bench.now() + Duration::minutes(1));
        let check = check().unwrap();
        assert!(check.detail.contains(&since), "{}", check.detail);
        assert!(check.detail.contains("hub unreachable"), "{}", check.detail);
        // No command mends it.
        assert_eq!(check.fix, None);
        case.bench.clock.advance(Duration::minutes(1));
    }
    let operator = case.bench.bus.connect("operator");
    let checks = Ok(unit.checks());
    let shown = status::status(&operator, &case.bench.list, &checks).await;
    let text = shown.unwrap().text;
    assert!(text.contains("  stop at run: since "), "{text}");
    unit.advance_all().await;
    assert!(check().is_none());
}

/// One look reads the rows of all landings at once, and no row by itself, however many landings
/// and findings there are. What came since the look before is in the next.
#[tokio::test]
async fn a_look_reads_no_row_of_a_landing_by_itself() {
    let case = Case::new().await;
    let unit = case.bench.preparer();
    case.prepare().await;
    assert_eq!(states(&case.all_pass().await), DONE);
    let fix = case.by_hand(4).await;
    let gates = [3, 4].map(|pr| case.bench.bus.gate(&format!("get:{ROWS}{pr}")));
    let read = async { tokio::join!(gates[0].reached(), gates[1].reached()) };
    for _ in 0..2 {
        tokio::select! {
            biased;
            _ = unit.advance_all() => {}
            _ = gates[0].reached() => panic!("the row of #3 was read by itself"),
            _ = gates[1].reached() => panic!("the row of #4 was read by itself"),
        }
    }
    assert!(read.now_or_never().is_none());
    assert_eq!(case.bench.run("hgraph").await["commit"], json!(case.first));
    assert_ne!(fix, case.first);
}

/// A look can take minutes. What the forge says of an issue meanwhile is kept at once, so no
/// later message waits, and the same look takes it before its next step.
#[tokio::test]
async fn an_issue_waits_for_no_look() {
    let case = Case::new().await;
    let id = build(&case.prepare().await, "linux-x86_64");
    let unit = case.bench.preparer();
    let gate = case.bench.bus.gate(&format!("get:doc.builder.build.{id}"));
    let body = json!({ "kind": "issue-labelled", "number": 700, "names": ["release-blocker"] });
    let msg = case.told(body);
    let heard = async || {
        let doc = case.bench.unit().doc_get(HEARD).await.unwrap();
        doc.map_or(0, |doc| doc.value["said"].as_array().unwrap().len())
    };
    let meanwhile = async {
        gate.reached().await;
        // One that is delivered again is kept once.
        for _ in 0..2 {
            let kept = unit.issue("hgraph", &msg).now_or_never();
            kept.expect("it waits for no look").unwrap();
            assert_eq!(heard().await, 1);
        }
        gate.open();
    };
    tokio::join!(unit.advance_all(), meanwhile);
    unit.advance_all().await;
    assert_eq!(heard().await, 0);
    let key = "doc.release.issues.hgraph";
    let history = case.bench.unit().doc_get(key).await.unwrap().unwrap();
    assert_eq!(history.value["blockers"], json!([700]));
}

/// What was kept and could not be taken is there for the next look, and the hub's going away
/// between any two writes loses none of it.
#[tokio::test]
async fn what_the_forge_said_is_taken_once_the_hub_is_back() {
    for key in [
        HEARD,
        "doc.release.issues.hgraph",
        "doc.release.waits.hgraph",
    ] {
        let case = blocked().await;
        let newest = case.fix(4, Some(5)).await;
        case.bench.board.lock().unwrap().open.clear();
        case.issue("issue-closed", 700, &[]).await;
        case.issue("issue-labelled", 701, &["bug"]).await;
        case.bench.bus.cut(key, 0);
        case.look().await;
        let run = case.look().await;
        assert_eq!(run["commit"], json!(newest), "{key}");
        let heard = case.bench.unit().doc_get(HEARD).await.unwrap();
        assert_eq!(heard.unwrap().value["said"], json!([]), "{key}");
    }
}

const TESTS: &str = "doc.release.tests.hgraph";
const VERDICT: &str = "tester/evt.tester.verdict.v1.examples/ok/gate-pass.json";
const NOT_RUN: &str = "tester/evt.tester.not_run.v1.examples/ok/no-tester.json";

/// The tester says by `event`, an example with the identity of the recorded run, that the run of
/// the release build has ended, and the service keeps it. No look is made meanwhile.
async fn named(case: &Case, event: &str, build: &str, run: &str) {
    let key = format!("doc.tester.run.{run}");
    let record = case.bench.unit().doc_get(&key).await.unwrap();
    let record = record.unwrap().value;
    assert_eq!(record["build"], build);
    let mut whole = example(event);
    let body = whole["body"].as_object_mut().unwrap();
    for key in [
        "id", "repo", "build", "head", "base_sha", "tree", "host", "platform", "arch", "purpose",
        "unit", "status",
    ] {
        if let Some(said) = body.get_mut(key) {
            *said = record[key].clone();
        }
    }
    // A release is of no pull request.
    whole["env"]["about"] = json!({ "repo": record["repo"], "head": record["head"] });
    let settings = std::fs::read_to_string(case.bench.file()).unwrap();
    std::fs::write(case.bench.file(), "[release.prepare]\nserves = []\n").unwrap();
    deliver(case, vec![("tester.test-a", whole)]).await;
    std::fs::write(case.bench.file(), settings).unwrap();
    let kept = case.bench.unit().doc_get(TESTS).await.unwrap();
    let kept = kept.expect("the service keeps the run").value;
    assert_eq!(kept["builds"][build], json!([run]), "{kept}");
}

/// The tester's word names the run of a build, so a pass is judged without the records of every
/// other run, also after a restart. Where the named one is no pass, they are all looked at: a
/// retry that has not ended has no event.
#[tokio::test]
async fn a_pass_that_the_tester_named_needs_no_list_of_all_runs() {
    let case = Case::new().await;
    let run = case.prepare().await;
    let (linux, macos) = (build(&run, "linux-x86_64"), build(&run, "macos-arm64"));
    for id in [&linux, &macos] {
        case.fleet.built(id, |_| {}).await;
        let tests = case.fleet.tested(&case.bench, id, |_| {}).await;
        named(&case, VERDICT, id, &tests).await;
    }
    let list = case.bench.bus.gate("keys:doc.tester.run.");
    let unit = case.bench.preparer();
    tokio::select! {
        biased;
        _ = unit.advance_all() => {}
        () = list.reached() => panic!("every run was listed"),
    }
    let run = case.bench.run("hgraph").await;
    for platform in ["linux-x86_64", "macos-arm64"] {
        assert_eq!(row(&run, platform)["state"], "passed", "{platform}");
    }
}

#[tokio::test]
async fn a_failure_that_the_tester_named_gives_way_to_a_retry_that_runs() {
    let case = Case::new().await;
    let id = build(&case.prepare().await, "linux-x86_64");
    case.fleet.built(&id, |_| {}).await;
    let not_run = |r: &mut Value| r["status"] = json!("not-run");
    let first = case.fleet.tested(&case.bench, &id, not_run).await;
    named(&case, NOT_RUN, &id, &first).await;
    assert_eq!(row(&case.look().await, "linux-x86_64")["state"], "not_run");
    let runs = |r: &mut Value| {
        (r["status"], r["steps"]) = (json!("running"), json!([]));
        r["retry_of"] = json!(first);
    };
    let second = case.fleet.tested(&case.bench, &id, runs).await;
    let run = case.look().await;
    let linux = row(&run, "linux-x86_64");
    assert_eq!(
        (&linux["state"], &linux["run"]),
        (&json!("open"), &json!(second))
    );
}

/// No run takes away the rows of a repository that `serves` does not name. The tick does, of
/// what is out, and leaves what a first run there would need.
#[tokio::test]
async fn the_rows_of_a_repository_that_is_not_served_are_taken_away_too() {
    let case = Case::new().await;
    let rows = async || case.bench.unit().doc_keys(ROWS).await.unwrap();
    let at = case.bench.now();
    let world = &case.bench.world;
    world.publish("hgraph", "0.9.42", &case.first, at);
    case.fix(5, None).await;
    std::fs::write(case.bench.file(), "[release.prepare]\nserves = []\n").unwrap();
    let unit = case.bench.preparer();
    unit.advance_all().await;
    assert_eq!(rows().await.len(), 2);
    assert!(unit.start_due("tick-1").await.is_empty());
    unit.advance_all().await;
    assert_eq!(rows().await, [format!("{ROWS}5")]);
}

/// The tag of a release that was abandoned can still be on GitHub. Nothing of it is out, so the
/// rows since the release before it stay.
#[tokio::test]
async fn the_tag_of_an_abandoned_release_takes_no_row_away() {
    let case = Case::new().await;
    let rows = async || case.bench.unit().doc_keys(ROWS).await.unwrap();
    case.prepare().await;
    let at = case.bench.now();
    let world = &case.bench.world;
    world.publish("hgraph", "0.9.42", &case.first, at);
    case.bench
        .act("end-1", "hgraph", Act::Abandon("0.9.42"))
        .await;
    assert_eq!(case.bench.run("hgraph").await["state"], "abandoned");
    let before = rows().await;
    assert!(before.contains(&format!("{ROWS}3")), "{before:?}");
    std::fs::write(case.bench.file(), "[release.prepare]\nserves = []\n").unwrap();
    let unit = case.bench.preparer();
    assert!(unit.start_due("tick-1").await.is_empty());
    unit.advance_all().await;
    assert_eq!(rows().await, before);
}

fn run_check(unit: &hgl_ai_release::prepare::Preparer) -> Option<hgl_ai_kit::Check> {
    let mut checks = unit.checks().into_iter().filter(|c| c.name == "run-hgraph");
    let check = checks.next();
    assert!(checks.next().is_none());
    check
}

/// What the forge said cannot be read, and nobody knows what is lost with it. It stays, also when
/// more is said, and the run stops for it. The next run begins with the forge's list.
#[tokio::test]
async fn what_the_forge_said_and_cannot_be_read_stops_the_run() {
    let case = Case::new().await;
    case.prepare().await;
    let hub = case.bench.unit();
    let bad = json!({ "said": [{ "seq": 1, "kind": "issue-closed", "number": 7 }, { "seq": 2 }] });
    hub.doc_create(HEARD, bad.clone()).await.unwrap();
    let body = json!({ "kind": "issue-labelled", "number": 700, "names": ["release-blocker"] });
    let unit = case.bench.preparer();
    let error = unit.issue("hgraph", &case.told(body)).await.unwrap_err();
    assert!(!error.is::<hgl_ai_kit::HubError>(), "{error}");
    let kept = async || hub.doc_get(HEARD).await.unwrap().map(|doc| doc.value);
    unit.advance_all().await;
    assert_eq!(kept().await, Some(bad.clone()));
    let stop = case.bench.run("hgraph").await["stop"].take();
    assert_eq!(stop["command"], "hgl-ai release withdraw hgraph", "{stop}");
    assert!(stop["reason"].as_str().unwrap().contains(HEARD), "{stop}");
    end(&case, "ask-1").await;
    // Also without a run.
    unit.advance_all().await;
    assert!(run_check(&unit).unwrap().detail.contains(HEARD));
    assert_eq!(kept().await, Some(bad));
    let next = case.bench.prepare("hgraph", "ask-2").await;
    assert!(next["stop"].is_null(), "{next}");
    assert_eq!(kept().await, None);
    unit.advance_all().await;
    assert!(run_check(&unit).is_none());
}

/// While the unit is replaced two processes take what the forge said. The slower one does not put
/// an old closing over the opening that the other has taken since, wherever it was held.
#[tokio::test]
async fn an_old_closing_is_not_put_over_a_later_opening() {
    let waits = "doc.release.waits.hgraph";
    for point in [
        format!("get:{HEARD}"),
        "get:doc.release.issues.hgraph".to_owned(),
        format!("get:{waits}"),
        format!("put:{waits}"),
    ] {
        let case = blocked().await;
        case.issue("issue-closed", 700, &[]).await;
        let (slow, other) = (case.bench.preparer(), case.bench.preparer());
        let gate = case.bench.bus.gate(&point);
        let causes = async || {
            let doc = case.bench.unit().doc_get(waits).await.unwrap().unwrap();
            doc.value["causes"].clone()
        };
        let meanwhile = async {
            gate.reached().await;
            other.advance_all().await;
            case.issue("issue-opened", 700, &[]).await;
            other.advance_all().await;
            let (causes, writes) = (causes().await, case.bench.bus.writes().len());
            gate.open();
            (causes, writes)
        };
        let (_, (before, writes)) = tokio::join!(slow.advance_all(), meanwhile);
        assert_eq!(before[0]["issue"], 700, "{point}: {before}");
        assert!(before[0].get("ended").is_none(), "{point}: {before}");
        assert_eq!(causes().await, before, "{point}");
        // Nor for a moment: the forge's list would mend it in the same look.
        for write in &case.bench.bus.writes()[writes..] {
            let causes = write.value["causes"].as_array().into_iter().flatten();
            let mut ended = causes.filter(|cause| cause.get("ended").is_some());
            assert!(ended.next().is_none(), "{point}: {}", write.value);
        }
    }
}

/// A slow process read that there is no run, and another has started one since. What was said of an
/// issue after that is not taken for no run: the new one still hears of it.
#[tokio::test]
async fn what_was_said_to_a_later_run_is_not_taken_for_none() {
    let case = Case::new().await;
    case.issue("issue-labelled", 701, &["chore"]).await;
    let slow = case.bench.preparer();
    let gate = case.bench.bus.gate("get:doc.release.issues.hgraph");
    let meanwhile = async {
        gate.reached().await;
        case.prepare().await;
        let newer = case.fix(4, Some(5)).await;
        case.issue("issue-labelled", 700, &["release-blocker"])
            .await;
        case.issue("issue-closed", 700, &[]).await;
        gate.open();
        newer
    };
    let (_, newer) = tokio::join!(slow.advance_all(), meanwhile);
    let run = case.look().await;
    assert_eq!(run["commit"], json!(newer));
}

/// The same with what was said before: it stays until the run that is there now has it.
#[tokio::test]
async fn what_was_said_is_taken_by_the_run_that_started_meanwhile() {
    let case = Case::new().await;
    case.issue("issue-labelled", 700, &["release-blocker"])
        .await;
    let slow = case.bench.preparer();
    let gate = case.bench.bus.gate("get:doc.release.issues.hgraph");
    let meanwhile = async {
        gate.reached().await;
        let started = case.bench.preparer().start("hgraph", "ask-1", None).await;
        assert_eq!(started.unwrap(), Started::Yes);
        gate.open();
    };
    tokio::join!(slow.advance_all(), meanwhile);
    let waits = case.bench.unit().doc_get("doc.release.waits.hgraph").await;
    let waits = waits.unwrap().unwrap().value;
    let mut causes = waits["causes"].as_array().unwrap().iter();
    assert!(causes.any(|cause| cause["issue"] == 700), "{waits}");
}

/// A slow process read a run, and by the time it reads the waits they are those of the next run. It
/// does not write the earlier run's over them.
#[tokio::test]
async fn the_waits_of_a_later_run_are_not_written_over_for_an_earlier_one() {
    let waits = "doc.release.waits.hgraph";
    let case = Case::new().await;
    case.prepare().await;
    case.issue("issue-labelled", 701, &["chore"]).await;
    let (slow, other) = (case.bench.preparer(), case.bench.preparer());
    let done = tokio::sync::Notify::new();
    // After the run, and before the waits.
    let gate = case.bench.bus.gate("get:doc.release.issues.hgraph");
    let meanwhile = async {
        gate.reached().await;
        end(&case, "ask-1").await;
        let started = other.start("hgraph", "ask-2", None).await.unwrap();
        assert_eq!(started, Started::Yes);
        let newer = case.fix(4, Some(5)).await;
        case.issue("issue-labelled", 700, &["release-blocker"])
            .await;
        case.issue("issue-closed", 700, &[]).await;
        // The other has written the waits, and has taken nothing off yet.
        let wrote = case.bench.bus.gate(&format!("wrote:{waits}"));
        let release = async {
            wrote.reached().await;
            gate.open();
            done.notified().await;
            wrote.open();
        };
        tokio::join!(other.advance_all(), release);
        newer
    };
    let slow = async {
        slow.advance_all().await;
        done.notify_one();
    };
    let ((), newer) = tokio::join!(slow, meanwhile);
    let writes = case.bench.bus.writes();
    let of = writes.iter().filter(|w| w.name == waits);
    let mut runs: Vec<_> = of.map(|w| w.value["run"].clone()).collect();
    runs.dedup();
    assert_eq!(runs, ["ask-1", "ask-2"]);
    assert_eq!(case.look().await["commit"], json!(newer));
}

/// A repository that the settings do not name, and a hub that holds its looks up, are one check
/// with both. Once it is named, only the other is left, though no look comes to its end.
#[tokio::test]
async fn a_held_up_look_and_a_missing_name_are_both_told() {
    let case = Case::new().await;
    case.prepare().await;
    let unit = case.bench.preparer();
    let named = std::fs::read_to_string(case.bench.file()).unwrap();
    std::fs::write(case.bench.file(), "[release.prepare]\nserves = []\n").unwrap();
    unit.advance_all().await;
    let idle = run_check(&unit).unwrap();
    assert!(idle.detail.contains("serves"), "{}", idle.detail);
    let since = utc_stamp(case.bench.now());
    // It is taken, and the hub goes away before it is off the list.
    case.issue("issue-labelled", 701, &["bug"]).await;
    let held_up = async || {
        case.bench.bus.cut(HEARD, 0);
        unit.advance_all().await;
        let check = run_check(&unit).unwrap();
        let detail = &check.detail;
        assert!(
            detail.contains("hub unreachable") && detail.contains(&since),
            "{detail}"
        );
        check
    };
    let both = held_up().await;
    assert!(both.detail.starts_with(&idle.detail), "{}", both.detail);
    assert_eq!(both.fix, idle.fix);
    std::fs::write(case.bench.file(), named).unwrap();
    case.bench.clock.advance(Duration::minutes(1));
    let late = held_up().await;
    assert!(!late.detail.contains("serves"), "{}", late.detail);
    assert_eq!(late.fix, None);
    unit.advance_all().await;
    assert!(run_check(&unit).is_none());
}

/// Send an event as the unit that has the right to.
async fn publish(bench: &Bench, who: &str, id: &str, mut whole: Value) {
    let kind = whole["env"]["kind"].as_str().unwrap().to_owned();
    let v = u32::try_from(whole["env"]["v"].as_u64().unwrap()).unwrap();
    let mut draft = Draft::new(&kind, whole["body"].take()).v(v).id(id);
    draft.about = serde_json::from_value(whole["env"]["about"].take()).unwrap();
    if let Ok(seat) = serde_json::from_value(whole["env"]["seat_parts"].take()) {
        draft = draft.from_parts(seat, "reviewer");
        // A bridge stamps these two with the seat.
        let stamped = |key: &str| whole["env"][key].as_str().map(str::to_owned);
        (draft.account, draft.model) = (stamped("account"), stamped("model"));
    }
    bench.bus.connect(who).publish(draft).await.unwrap();
}

/// The proofs' events come to the service, each from the units that may send it.
#[tokio::test]
async fn the_service_takes_the_events_of_the_proofs() {
    let case = Case::new().await;
    case.open(700, "A key is lost", &["release-blocker"]);
    let run = case.prepare().await;
    let bench = &case.bench;
    let mut running = bench.start().await;
    let publish = async |who: &str, id: &str, whole: Value| publish(bench, who, id, whole).await;
    let state = |id: String, state: &'static str| {
        move |hub: &hgl_ai_kit::hub::memory::MemoryHub| {
            let writes = hub.writes();
            let run = writes.iter().rfind(|w| w.name == "doc.release.run.hgraph");
            let rows = run.and_then(|run| run.value["proofs"].as_array().cloned());
            let mut rows = rows.into_iter().flatten();
            rows.any(|row| row["build"] == json!(id) && row["state"] == state)
        }
    };
    // The tester's verdict wakes the run, which reads the record.
    let linux = build(&run, "linux-x86_64");
    case.fleet.pass(bench, &linux).await;
    let mut verdict = example("tester/evt.tester.verdict.v1.examples/ok/gate-pass.json");
    (verdict["body"]["purpose"], verdict["body"]["unit"]) = (json!("release"), json!("repository"));
    publish("tester.test-a", "verdict-1", verdict).await;
    bench.bus.until(state(linux, "passed")).await;
    // So does the builder's.
    let macos = build(&run, "macos-arm64");
    fails(&case, &macos).await;
    let name = "builder/evt.builder.built.v2.examples/ok/release-pass-unit.json";
    let mut built = example(name);
    built["body"]["unit"] = json!("repository");
    publish("builder.build-a", "built-1", built).await;
    bench.bus.until(state(macos, "failed")).await;
    // A receipt, and an issue that is closed.
    let whole = answers(receipt(9, 12, "clean"), 4000);
    publish("bridge.host-a", "receipt-1", whole).await;
    let closed = json!({
        "env": { "kind": "evt.forge.issue", "v": 1, "about": { "repo": "hgraph" } },
        "body": {
            "kind": "issue-closed", "number": 700, "closed_at": "2026-12-24T06:00:00Z",
        },
    });
    bench.board.lock().unwrap().open.clear();
    publish("forge", "closed-1", closed).await;
    let blockers_done = |hub: &hgl_ai_kit::hub::memory::MemoryHub| {
        let writes = hub.writes();
        let run = writes.iter().rfind(|w| w.name == "doc.release.run.hgraph");
        run.is_some_and(|run| step(&run.value, "blockers")["state"] == "done")
    };
    bench.bus.until(blockers_done).await;
    // What the coordinator decided about any task: this one is no review of the unit's.
    let name = "coordinator/evt.coordinator.decision.v2.examples/ok/review.json";
    let mut decided = example(name);
    decided["env"]["about"]["repo"] = json!("hgraph");
    publish("coordinator", "decided-1", decided).await;
    let ids = ["verdict-1", "built-1", "receipt-1", "closed-1", "decided-1"];
    let done = running.wait(|s| ids.iter().all(|id| s.handled.iter().any(|h| h.1 == *id)));
    let done = done.await;
    assert!(
        done.handled.iter().all(|h| h.2 == Handled::Done),
        "{done:?}"
    );
    let row = bench.unit().doc_get("doc.release.landing.hgraph.9").await;
    let row = row.unwrap().unwrap().value;
    let kept = json!([{
        "seq": row["verdicts"][0]["seq"], "head": head(9), "issue": 12, "clean": true,
        "by": "bridge.host-a", "checkout": 4000, "at": utc_stamp(bench.now()),
    }]);
    assert_eq!(row["verdicts"], kept);
}
