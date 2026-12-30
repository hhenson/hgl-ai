use super::super::{Events, Passed, event, scan};
use super::*;
use anyhow::{Context, Result};
use serde_json::json;
use tokio::time::{Duration, Instant, advance};

macro_rules! example {
    ($path:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../../../../../contracts/",
            $path,
            ".json"
        )))
        .unwrap()
    };
}

fn risk(pr: u64, issue: u64) -> Value {
    let mut doc = example!("forge/doc.forge.risk.v1.examples/ok/closes-nothing");
    doc["pr"] = json!(pr);
    for key in ["named", "to"] {
        doc["read"]["task"][key]["number"] = json!(issue);
    }
    doc["read"]["subjects"][0]["number"] = json!(pr);
    doc["read"]["subjects"][1]["number"] = json!(issue);
    doc
}

/// PR 12 for issue 7 and PR 14 for issue 13. PR 14 also closes an issue of
/// another repository, which has moved.
fn risks() -> Vec<Value> {
    let mut second = risk(14, 13);
    second["read"]["closing"]["references"] = json!([{
        "named":{"full_repo":"acme/Tools","number":55},"is":"issue",
        "to":{"full_repo":"acme/kit","number":56}
    }]);
    vec![risk(12, 7), second]
}

fn evidence() -> (Tasks, Vec<Bound>) {
    let mark = example!("lander/landing-attempt.v7.examples/ok/units");
    let land = &mark["land"];
    let mut tasks = Tasks::read(land, false).unwrap();
    tasks.related = related(&risks());
    assert!(tasks.related.is_some());
    let bounds = serde_json::from_value(land["evidence"]["hub"].clone()).unwrap();
    (tasks, bounds)
}

/// One event of each bound kind but turns.
fn examples() -> Vec<Value> {
    vec![
        example!("forge/evt.forge.issue.v1.examples/ok/labelled"),
        example!("forge/evt.forge.comment.v1.examples/ok/created"),
        example!("forge/evt.forge.pr.v1.examples/ok/labelled"),
        example!("forge/evt.forge.review.v1.examples/ok/changes"),
        example!("builder/evt.builder.built.v2.examples/ok/gate"),
        example!("builder/evt.builder.not_run.v1.examples/ok/no-builder"),
        example!("tester/evt.tester.verdict.v1.examples/ok/gate-pass"),
        example!("tester/evt.tester.not_run.v1.examples/ok/retry"),
        example!("roles/evt.roles.ready.v1.examples/ok/rule-with-another-need"),
        example!("roles/evt.roles.receipt.v2.examples/ok/v3-review-of-final-x"),
        example!("roles/evt.roles.signoff.v2.examples/ok/signoff"),
    ]
}

/// Give every name in the event this repository and this number.
fn rename(value: &mut Value, repo: &str, n: u64) {
    match value {
        Value::Object(fields) => {
            for (key, child) in fields {
                match key.as_str() {
                    "repo" => *child = json!(repo),
                    "issue" | "number" | "pr" => *child = json!(n),
                    _ => rename(child, repo, n),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                rename(item, repo, n);
            }
        }
        _ => {}
    }
}

fn read(tasks: &Tasks, bounds: &[Bound], wire: &Value) -> Result<()> {
    let subject = wire["env"]["kind"].as_str().unwrap();
    let data = serde_json::to_vec(wire).unwrap();
    event(tasks, bounds, 4200, (subject, data.as_slice()), &mut None)
}

fn passed(result: Result<()>) -> (u64, u64) {
    let err = result.unwrap_err();
    let passed = err.downcast_ref::<Passed>();
    let passed = passed.unwrap_or_else(|| panic!("{err:#}"));
    (passed.after, passed.found)
}

#[test]
fn each_kind_passes_for_other_work_and_refuses_for_a_member() {
    let (mut tasks, bounds) = evidence();
    let mut all = examples();
    for wire in &mut all {
        let kind = wire["env"]["kind"].clone();
        rename(wire, "Demo", 99);
        read(&tasks, &bounds, wire).unwrap_or_else(|e| panic!("{kind}: {e:#}"));
        for member in [7, 12, 13, 14] {
            rename(wire, "Demo", member);
            assert_eq!(passed(read(&tasks, &bounds, wire)), (4100, 4200), "{kind}");
            rename(wire, "elsewhere", member);
            read(&tasks, &bounds, wire).unwrap_or_else(|e| panic!("{kind}: {e:#}"));
        }
    }
    // Without the risk records nothing is known to be of others.
    tasks.related = None;
    for wire in &all {
        passed(read(&tasks, &bounds, wire));
    }
}

#[test]
fn an_issue_that_a_member_closes_refuses_under_both_its_names() {
    let (tasks, bounds) = evidence();
    let mut wire = examples().remove(0);
    for (repo, n, refuses) in [
        ("tools", 55, true),
        ("kit", 56, true),
        ("tools", 56, false),
        ("demo", 55, false),
    ] {
        rename(&mut wire, repo, n);
        let result = read(&tasks, &bounds, &wire);
        assert_eq!(result.is_err(), refuses, "{repo}#{n}");
    }
}

#[test]
fn an_unknown_closing_reference_leaves_nothing_to_pass() {
    let mut docs = risks();
    docs[1]["read"]["closing"]["references"][0] = json!({"is":"unknown","reason":"gone",
        "named":{"full_repo":"acme/tools","number":55}});
    assert!(related(&docs).is_none());
    docs[1]["read"]["closing"] = json!({"state":"unknown","reason":"not read"});
    assert!(related(&docs).is_none());
}

#[test]
fn a_commit_or_the_gate_work_of_the_train_refuses_under_any_task() {
    let (tasks, bounds) = evidence();
    let mut built = examples().remove(4);
    rename(&mut built, "demo", 99);
    read(&tasks, &bounds, &built).unwrap();
    for (path, value) in [
        ("/env/about/head", "b".repeat(40)),
        ("/body/head", "e".repeat(40)),
        ("/body/id", "20261222-120000-ab0001".into()),
    ] {
        let mut ours = built.clone();
        *ours.pointer_mut(path).unwrap() = json!(value);
        assert_eq!(passed(read(&tasks, &bounds, &ours)), (4100, 4200), "{path}");
    }
    let mut verdict = examples().remove(6);
    rename(&mut verdict, "demo", 99);
    verdict["body"]["build"] = json!("20261222-120000-ab0002");
    passed(read(&tasks, &bounds, &verdict));
    // The base is of every change that is gated on this main.
    built["body"]["base_sha"] = json!("a".repeat(40));
    read(&tasks, &bounds, &built).unwrap();
}

#[test]
fn what_is_not_certain_refuses() {
    let (tasks, bounds) = evidence();
    let mut wire = examples().remove(9);
    rename(&mut wire, "demo", 99);
    read(&tasks, &bounds, &wire).unwrap();
    for (path, bad) in [
        ("/env/sender", json!("forge")),
        ("/env/sender", json!("bridge")),
        ("/env/v", json!(77)),
        ("/env/about", json!({"issue":99})),
        ("/body/repo", json!("other")),
        ("/body/pr", json!(12)),
        ("/body/reviewer/issue", json!(13)),
        ("/body/verdict", json!("unheard-of")),
    ] {
        let mut changed = wire.clone();
        *changed.pointer_mut(path).unwrap() = bad;
        assert_eq!(
            passed(read(&tasks, &bounds, &changed)),
            (4100, 4200),
            "{path}"
        );
    }
    let mut nameless = examples().remove(4);
    nameless["env"]["about"] = json!({"repo":"demo"});
    passed(read(&tasks, &bounds, &nameless));
}

/// A label a second, and each read takes a second too. So as many events
/// arrive during the check as there were before it.
struct Busy {
    start: Instant,
    created: Value,
    hold: u64,
}

const FIRST: u64 = 4100;

impl Busy {
    fn new(bounds: &[Bound], hold: u64) -> Self {
        Self {
            start: Instant::now(),
            created: json!(bounds[0].created),
            hold,
        }
    }

    fn last(&self) -> u64 {
        FIRST + self.start.elapsed().as_secs()
    }
}

impl Events for Busy {
    async fn info(&self) -> Result<Value> {
        Ok(json!({"config":{"name":"EVT"},"created":self.created,
            "state":{"first_seq":1,"last_seq":self.last()}}))
    }

    async fn read(&self, seq: u64) -> Result<(String, Vec<u8>)> {
        advance(Duration::from_secs(1)).await;
        (seq <= self.last()).then_some(()).context("no event yet")?;
        let mut wire = examples().remove(if seq == self.hold { 2 } else { 0 });
        if seq == self.hold {
            rename(&mut wire, "demo", 14);
            wire["body"]["names"] = json!(["hold"]);
        } else {
            rename(&mut wire, "demo", seq);
        }
        let subject = wire["env"]["kind"].as_str().unwrap().to_owned();
        Ok((subject, serde_json::to_vec(&wire)?))
    }
}

#[tokio::test(start_paused = true)]
async fn a_group_lands_while_an_unrelated_issue_changes_every_second() {
    let (tasks, bounds) = evidence();
    let busy = Busy::new(&bounds, 0);
    advance(Duration::from_secs(150)).await;
    scan(&busy, &bounds, &tasks).await.unwrap();
    assert_eq!(busy.last(), FIRST + 300, "the check followed the traffic");
}

#[tokio::test(start_paused = true)]
async fn a_hold_label_among_unrelated_issue_events_refuses_the_attempt() {
    let (tasks, bounds) = evidence();
    // The newest event when the check begins.
    let hold = FIRST + 150;
    let busy = Busy::new(&bounds, hold);
    advance(Duration::from_secs(150)).await;
    let result = scan(&busy, &bounds, &tasks).await;
    assert_eq!(passed(result), (4100, hold));
}
