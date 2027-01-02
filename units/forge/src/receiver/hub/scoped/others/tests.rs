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

#[tokio::test(start_paused = true)]
async fn a_repository_group_of_one_has_the_same_last_check() {
    let mark = example!("lander/landing-attempt.v9.examples/ok/one-member");
    let mut tasks = Tasks::read(&mark["land"], false).unwrap();
    tasks.related = related(&[risk(12, 7)]);
    let bounds: Vec<Bound> =
        serde_json::from_value(mark["land"]["evidence"]["hub"].clone()).unwrap();
    let mut all = examples();
    all.push(example!("bridge/evt.bridge.turn.v3.examples/ok/displaced"));
    for mut wire in all {
        let kind = wire["env"]["kind"].clone();
        let after = if kind == "evt.bridge.turn" {
            4110
        } else {
            4100
        };
        // Neither 13 nor 14 is of this group.
        for other in [13, 14, 99] {
            rename(&mut wire, "Demo", other);
            read(&tasks, &bounds, &wire).unwrap_or_else(|e| panic!("{kind} {other}: {e:#}"));
        }
        let busy = Busy::new(&bounds, Some(wire.clone())).await;
        scan(&busy, &bounds, &tasks).await.unwrap();
        for member in [7, 12] {
            rename(&mut wire, "Demo", member);
            assert_eq!(
                passed(read(&tasks, &bounds, &wire)),
                (after, 4200),
                "{kind}"
            );
            let busy = Busy::new(&bounds, Some(wire.clone())).await;
            let found = passed(scan(&busy, &bounds, &tasks).await);
            assert_eq!(found, (after, NEWEST), "{kind}");
        }
        // Without its repository an event is of no certain task.
        rename(&mut wire, "Demo", 99);
        wire["env"]["about"] = json!({"issue":99});
        for key in ["repo", "seat", "task", "target"] {
            wire["body"].as_object_mut().unwrap().remove(key);
        }
        assert!(read(&tasks, &bounds, &wire).is_err(), "{kind}");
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
fn an_issue_that_only_the_memory_of_labels_names_refuses() {
    let (mut tasks, bounds) = evidence();
    let mut docs = risks();
    docs[0]["seen"] = json!({"whole":true,"labels":[{
        "full_repo":"acme/kit","number":71,"label":"risk-high",
        "names":[{"full_repo":"acme/tools","number":70}]
    }]});
    let mut wire = examples().remove(0);
    // The place where the label was seen, and the name that led there.
    for (repo, n) in [("kit", 71), ("tools", 70)] {
        rename(&mut wire, repo, n);
        tasks.related = related(&risks());
        read(&tasks, &bounds, &wire).unwrap();
        tasks.related = related(&docs);
        assert_eq!(passed(read(&tasks, &bounds, &wire)), (4100, 4200), "{repo}");
    }
    rename(&mut wire, "kit", 70);
    read(&tasks, &bounds, &wire).unwrap();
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
fn a_commit_or_gate_work_counts_where_it_is_stated_and_not_in_free_text() {
    let (tasks, bounds) = evidence();
    let ours = ["b".repeat(40), "20261222-120000-ab0001".to_owned()];
    let mut comment = examples().remove(1);
    let mut issue = examples().remove(0);
    let mut review = examples().remove(3);
    let mut ready = examples().remove(8);
    let mut built = examples().remove(4);
    for wire in [
        &mut comment,
        &mut issue,
        &mut review,
        &mut ready,
        &mut built,
    ] {
        rename(wire, "demo", 99);
    }
    for value in &ours {
        comment["body"]["body"] = json!(value);
        issue["body"]["title"] = json!(value);
        issue["body"]["names"] = json!([value]);
        review["body"]["body"] = json!(value);
        ready["body"]["text"] = json!(value);
        for wire in [&comment, &issue, &review, &ready] {
            let kind = &wire["env"]["kind"];
            read(&tasks, &bounds, wire).unwrap_or_else(|e| panic!("{kind}: {e:#}"));
        }
    }
    for (path, value) in ["/body/head", "/body/id"].into_iter().zip(&ours) {
        let mut gate = built.clone();
        *gate.pointer_mut(path).unwrap() = json!(value);
        assert_eq!(passed(read(&tasks, &bounds, &gate)), (4100, 4200), "{path}");
    }
    review["env"]["about"]["head"] = json!(ours[0]);
    passed(read(&tasks, &bounds, &review));
}

/// The places of the strings that are a whole commit or a whole work ID.
fn stated_at(value: &Value, at: &str, found: &mut Vec<(String, bool)>) {
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    match value {
        Value::Object(fields) => {
            for (key, child) in fields {
                stated_at(child, &format!("{at}/{key}"), found);
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                stated_at(item, &format!("{at}/{i}"), found);
            }
        }
        Value::String(s) if s.len() == 40 && hex(s) => found.push((at.to_owned(), true)),
        Value::String(s) if s.len() == 22 && hex(&s.replace('-', "")) => {
            found.push((at.to_owned(), false));
        }
        _ => {}
    }
}

#[test]
fn every_commit_and_work_field_of_the_published_events_is_read() {
    let (tasks, bounds) = evidence();
    let mut all = examples();
    all.extend([
        example!("builder/evt.builder.built.v2.examples/ok/release-pass-packed"),
        example!("builder/evt.builder.built.v2.examples/ok/artifact-reused-marked"),
        example!("builder/evt.builder.built.v2.examples/ok/release-pass-unit"),
        example!("tester/evt.tester.verdict.v1.examples/ok/rehearsal-fail"),
        example!("forge/evt.forge.pr.v1.examples/ok/merged"),
    ]);
    for wire in &all {
        let mut places = Vec::new();
        stated_at(wire, "", &mut places);
        for (path, commit) in places {
            let ours = if commit {
                "c".repeat(40)
            } else {
                "20261222-120000-cd0002".to_owned()
            };
            let mut changed = wire.clone();
            *changed.pointer_mut(&path).unwrap() = json!(ours);
            let mut names = Names::default();
            names.take(wire["env"]["kind"].as_str().unwrap(), &changed);
            let taken = if commit { &names.commits } else { &names.works };
            assert!(
                taken.contains(&ours.as_str()),
                "{}{path}",
                wire["env"]["kind"]
            );
            passed(read(&tasks, &bounds, &changed));
        }
    }
}

#[test]
fn work_of_another_repository_passes_without_an_issue_or_pull_request() {
    let (tasks, bounds) = evidence();
    let release = example!("builder/evt.builder.built.v2.examples/ok/release-pass-unit");
    let nightly = example!("tester/evt.tester.verdict.v1.examples/ok/nightly-fail");
    for wire in [
        &release,
        &nightly,
        &example!("builder/evt.builder.built.v2.examples/ok/artifact-marked-source"),
    ] {
        let kind = &wire["env"]["kind"];
        read(&tasks, &bounds, wire).unwrap_or_else(|e| panic!("{kind}: {e:#}"));
        // In the repository of the train it can be of any change.
        let mut here = wire.clone();
        rename(&mut here, "Demo", 99);
        assert_eq!(passed(read(&tasks, &bounds, &here)), (4100, 4200), "{kind}");
    }
    for (path, bad) in [
        ("/env/about/repo", json!("demo")),
        ("/env/about/head", json!("b".repeat(40))),
        ("/body/repo", json!("demo")),
        ("/body/repo", Value::Null),
        ("/body/head", json!("d".repeat(40))),
        ("/body/version", json!("e".repeat(40))),
        ("/body/id", json!("20261222-120000-ab0003")),
        ("/body/purpose", json!("gate")),
        ("/body/purpose", Value::Null),
        ("/env/sender", json!("forge")),
    ] {
        let mut changed = release.clone();
        *changed.pointer_mut(path).unwrap() = bad;
        assert_eq!(
            passed(read(&tasks, &bounds, &changed)),
            (4100, 4200),
            "{path}"
        );
    }
    let mut ours = nightly;
    ours["body"]["build"] = json!("20261222-120000-ab0002");
    passed(read(&tasks, &bounds, &ours));
    // A set of builds states no one repository's purpose.
    let rehearsal = example!("tester/evt.tester.verdict.v1.examples/ok/rehearsal-fail");
    passed(read(&tasks, &bounds, &rehearsal));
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
}

/// A label on another issue or a release of another repository a second, and
/// each read takes a second too. So as many events arrive during the check as
/// there were before it.
struct Busy {
    start: Instant,
    created: Value,
    first_seq: u64,
    /// What races the attempt, and its place.
    race: Option<(u64, Value)>,
    /// The document that was written after its bound was read.
    written: Option<&'static str>,
}

const FIRST: u64 = 4100;
/// The newest event when the check begins.
const NEWEST: u64 = FIRST + 150;

impl Busy {
    async fn new(bounds: &[Bound], race: Option<Value>) -> Self {
        let start = Instant::now();
        advance(Duration::from_secs(NEWEST - FIRST)).await;
        Self {
            start,
            created: json!(bounds[0].created),
            first_seq: 1,
            race: race.map(|wire| (NEWEST, wire)),
            written: None,
        }
    }

    fn last(&self) -> u64 {
        FIRST + self.start.elapsed().as_secs()
    }
}

impl Events for Busy {
    async fn document(&self, bound: &Bound) -> Result<()> {
        anyhow::ensure!(
            self.written != Some(bound.subject.as_str()),
            Passed {
                stream: bound.stream.clone(),
                subject: bound.subject.clone(),
                after: bound.after,
                found: bound.after + 1,
            }
        );
        Ok(())
    }

    async fn info(&self) -> Result<Value> {
        Ok(json!({"config":{"name":"EVT"},"created":self.created,
            "state":{"first_seq":self.first_seq,"last_seq":self.last()}}))
    }

    async fn read(&self, seq: u64) -> Result<(String, Vec<u8>)> {
        advance(Duration::from_secs(1)).await;
        (seq <= self.last()).then_some(()).context("no event yet")?;
        let wire = match &self.race {
            Some((at, wire)) if *at == seq => wire.clone(),
            _ => {
                if seq.is_multiple_of(2) {
                    example!("builder/evt.builder.built.v2.examples/ok/release-pass-unit")
                } else {
                    about(examples().remove(0), seq)
                }
            }
        };
        let subject = wire["env"]["kind"].as_str().unwrap().to_owned();
        Ok((subject, serde_json::to_vec(&wire)?))
    }
}

#[tokio::test(start_paused = true)]
async fn a_group_lands_while_unrelated_events_arrive_every_second() {
    let (tasks, bounds) = evidence();
    let busy = Busy::new(&bounds, None).await;
    scan(&busy, &bounds, &tasks).await.unwrap();
    assert_eq!(busy.last(), NEWEST + 150, "the check followed the traffic");
}

/// The same traffic with one event about PR 14 or its task as the newest.
async fn refuses(race: Value) {
    let (tasks, bounds) = evidence();
    let subject = race["env"]["kind"].as_str().unwrap().to_owned();
    let busy = Busy::new(&bounds, Some(race)).await;
    let err = scan(&busy, &bounds, &tasks).await.unwrap_err();
    let passed = err.downcast_ref::<Passed>();
    let passed = passed.unwrap_or_else(|| panic!("{subject}: {err:#}"));
    assert_eq!(
        (passed.subject.as_str(), passed.after, passed.found),
        (subject.as_str(), 4100, NEWEST)
    );
}

fn about(mut wire: Value, n: u64) -> Value {
    rename(&mut wire, "demo", n);
    wire
}

#[tokio::test(start_paused = true)]
async fn a_hold_label_on_a_member_or_its_task_refuses_the_racing_attempt() {
    for (example, n) in [(0, 13), (2, 14)] {
        let mut label = about(examples().remove(example), n);
        label["body"]["names"] = json!(["hold"]);
        refuses(label).await;
    }
}

/// The record of PR 40 for issue 12, which also closes issue 41. Its memory lost
/// a label for good, and that must not hold the landing for as long as it lives.
#[tokio::test(start_paused = true)]
async fn a_label_that_did_not_fit_holds_no_landing_and_hides_no_hold() {
    let doc = example!(
        "forge/doc.forge.risk.v1.examples/ok/seen-label-did-not-fit-removed-by-the-owner-since"
    );
    assert_eq!(doc["seen"]["whole"], false);
    let mut mark = example!("lander/landing-attempt.v7.examples/ok/units");
    mark["land"]["members"][0]["pr"] = json!(40);
    mark["land"]["members"][0]["issue"] = json!(12);
    let mut tasks = Tasks::read(&mark["land"], false).unwrap();
    tasks.related = related(&[doc, risk(14, 13)]);
    let (_, bounds) = evidence();

    let busy = Busy::new(&bounds, None).await;
    scan(&busy, &bounds, &tasks).await.unwrap();
    for (example, n) in [(0, 12), (2, 40), (0, 41)] {
        let mut hold = about(examples().remove(example), n);
        hold["body"]["names"] = json!(["hold"]);
        let busy = Busy::new(&bounds, Some(hold)).await;
        let result = scan(&busy, &bounds, &tasks).await;
        assert_eq!(passed(result), (4100, NEWEST), "{n}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_head_of_a_member_refuses_the_racing_attempt() {
    let push = example!("forge/evt.forge.pr.v1.examples/ok/synchronized");
    refuses(about(push, 14)).await;
}

#[tokio::test(start_paused = true)]
async fn a_new_review_of_a_member_refuses_the_racing_attempt() {
    refuses(about(examples().remove(3), 14)).await;
    refuses(about(examples().remove(9), 14)).await;
    refuses(about(
        example!("roles/evt.roles.receipt.v2.examples/ok/findings"),
        14,
    ))
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_gate_result_of_a_member_refuses_the_racing_attempt() {
    for example in 4..=7 {
        refuses(about(examples().remove(example), 14)).await;
    }
    // A run on a build of this gate, whatever task it names.
    let mut again = about(examples().remove(6), 99);
    again["body"]["build"] = json!("20261222-120000-ab0001");
    refuses(again).await;
}

#[tokio::test(start_paused = true)]
async fn a_later_write_of_any_bound_document_refuses_the_racing_attempt() {
    let (tasks, bounds) = evidence();
    for (subject, after) in [
        ("$KV.doc_rules.rules", 31),
        ("$KV.doc_forge.risk.demo.14", 96),
        ("$KV.doc_owner.thread.>", 44),
        ("$KV.doc_builder.build.20261222-120000-ab0001", 871),
        ("$KV.doc_tester.run.20261222-120000-cd0001", 513),
    ] {
        let mut busy = Busy::new(&bounds, None).await;
        busy.written = Some(subject);
        let result = scan(&busy, &bounds, &tasks).await;
        assert_eq!(passed(result), (after, after + 1), "{subject}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_compile_train_has_the_same_last_check() {
    let mark = example!("lander/landing-attempt.v8.examples/ok/build-only");
    let mut tasks =
        crate::receiver::train::Mark::read(&format!("lander mark\n\n{mark}"), |_, _| {})
            .unwrap()
            .tasks
            .unwrap();
    tasks.related = related(&risks());
    let bounds: Vec<Bound> =
        serde_json::from_value(mark["land"]["evidence"]["hub"].clone()).unwrap();
    let compiled = example!("builder/evt.builder.compiled.v1.examples/ok/build-only");
    let mut other = compiled.clone();
    rename(&mut other, "Demo", 99);
    other["env"]["id"] = json!("compiled-train-99");
    other["env"]["about"]["head"] = json!("9".repeat(40));
    other["body"]["job"]["head"] = json!("9".repeat(40));
    other["body"]["job"]["tree"] = json!("8".repeat(40));
    other["body"]["job"]["id"] = json!("20261231-120000-ab9999");
    // Without verified compile event IDs from proof verification, nothing passes.
    assert_eq!(passed(read(&tasks, &bounds, &other)), (4100, 4200));
    tasks.compile_events = BTreeSet::from(["compiled-train-14".into()]);
    read(&tasks, &bounds, &other).unwrap();
    let busy = Busy::new(&bounds, Some(other.clone())).await;
    scan(&busy, &bounds, &tasks).await.unwrap();
    // Same event ID, members, tip, tree or bound compile job ID all refuse.
    for (path, value) in [
        ("/env/id", json!("compiled-train-14")),
        ("/env/about/issue", json!(7)),
        ("/env/about/pr", json!(12)),
        ("/body/job/head", json!("e".repeat(40))),
        ("/body/job/tree", json!("f".repeat(40))),
        ("/body/job/id", json!("20261231-120000-ab7606")),
    ] {
        let mut ours = other.clone();
        *ours.pointer_mut(path).unwrap() = value;
        assert_eq!(passed(read(&tasks, &bounds, &ours)), (4100, 4200), "{path}");
    }
    let mut busy = Busy::new(&bounds, None).await;
    busy.written = Some("$KV.doc_builder.compile.20261231-120000-ab7606");
    let result = scan(&busy, &bounds, &tasks).await;
    assert_eq!(passed(result), (870, 871));
    // A compile receipt added to compile_docs is rechecked under locks too.
    tasks.compile_docs.push(Bound {
        stream: "KV_doc_builder".into(),
        subject: "$KV.doc_builder.compile-receipt.compiled-train-14".into(),
        after: 901,
        created: bounds[0].created,
    });
    let busy = Busy::new(&bounds, None).await;
    scan(&busy, &bounds, &tasks).await.unwrap();
    let mut busy = Busy::new(&bounds, None).await;
    busy.written = Some("$KV.doc_builder.compile-receipt.compiled-train-14");
    let result = scan(&busy, &bounds, &tasks).await;
    assert_eq!(passed(result), (901, 902));
    // Expiry past the cited compile place (4001) refuses even while bound.after (4100) stays covered.
    let mut busy = Busy::new(&bounds, None).await;
    busy.first_seq = 4002;
    assert!(scan(&busy, &bounds, &tasks).await.is_err());
}
