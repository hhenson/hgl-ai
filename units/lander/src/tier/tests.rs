use super::*;
use crate::risk::{Issues, Stay};
use hgl_ai_kit::Place;
use serde_json::json;

fn paths<const N: usize>(items: [&str; N]) -> BTreeSet<String> {
    items.into_iter().map(String::from).collect()
}

const SENSITIVE_TASK: &str = "risk:sensitive on task #7, which no removal clears";

fn labels(task: &[String], pull: &[String]) -> Labels {
    let subject = |names: &[String]| LabelHistory {
        current: names.to_vec(),
        high: has_label(names, "risk-high").then(|| "risk-high".into()),
        sensitive: has_label(names, "risk:sensitive").then(|| SENSITIVE_TASK.into()),
    };
    Labels {
        task: "#7".into(),
        issue: subject(task),
        pr: subject(pull),
        ..Default::default()
    }
}

#[test]
fn repository_global_paths_extend_the_defaults_for_review_carry() {
    let mut file = json!({"landing":{"overriders":[]},"github":{"gate":{"demo":{}}}});
    let defaults = [".github/", "Cargo.toml", "Cargo.lock"];
    assert_eq!(global_paths(&file, "demo").unwrap(), defaults);
    file["github"]["gate"]["demo"]["global_paths"] = json!([]);
    assert_eq!(global_paths(&file, "demo").unwrap(), defaults);
    file["github"]["gate"]["demo"]["global_paths"] = json!(["contracts/"]);
    assert_eq!(
        global_paths(&file, "demo").unwrap(),
        ["contracts/", ".github/", "Cargo.toml", "Cargo.lock"]
    );
    file["github"]["gate"]["demo"]["global_paths"] = json!([""]);
    assert!(global_paths(&file, "demo").is_err());
}

#[test]
fn read_paths_are_prefixes_and_none_is_empty() {
    let mut file = json!({"landing":{"overriders":[]},"github":{"gate":{"demo":{}}}});
    assert!(read_paths(&file, "demo").unwrap().is_empty());
    let mut set = |listed: Value| {
        file["github"]["gate"]["demo"]["read_paths"] = listed;
        read_paths(&file, "demo")
    };
    assert!(set(json!([])).unwrap().is_empty());
    let listed = set(json!(["context/roles/", "context/core.md"])).unwrap();
    for (path, touched) in [
        ("context/roles/a.md", true),
        ("context/core.md", true),
        ("context/core.md.old", true),
        ("context/Core.md", false),
        ("docs/context/core.md", false),
    ] {
        assert_eq!(touches(&paths(["a", path]), &listed), touched, "{path}");
    }
    for bad in [json!([""]), json!(["context/", ""]), json!("context/")] {
        assert!(set(bad.clone()).is_err(), "{bad}");
    }
}

#[test]
fn shared_landing_examples_and_invalid_settings() {
    macro_rules! example {
        ($name:literal) => {
            serde_json::from_str::<Value>(include_str!(concat!(
                "../../../../contracts/lander/file.lander.landing.v1.examples/",
                $name,
                ".json"
            )))
            .unwrap()
        };
    }
    let settings = example!("ok/tiers-and-bar");
    assert!(Gate::read(&settings, "absent").is_err());
    for mut settings in [settings, example!("ok/forge-landing")] {
        let task = ["risk:ordinary".into(), "bug".into(), "tier-1".into()];
        let unresolved = Gate::read(&settings, "hgl-ai").unwrap();
        assert!(
            unresolved
                .assess(&paths([]), &labels(&task, &["tier-2".into()]))
                .unwrap_err()
                .to_string()
                .contains("unresolved tier3_paths")
        );
        settings["github"]["gate"]["hgl-ai"]["tier3_paths"] = json!([]);
        let gate = Gate::read(&settings, "hgl-ai").unwrap();
        for files in [
            paths([]),
            paths(["README.md"]),
            paths(["docs/a.md", "x/tests/a", "src/parser_tests.rs"]),
            paths(["src/lib.rs"]),
            paths(["docs/roles.md", "src/lib.rs"]),
            paths(["tests/Cargo.toml"]),
        ] {
            let check = |pr: &[String]| gate.assess(&files, &labels(&task, pr));
            let missing = check(&[]).unwrap_err();
            assert_eq!(missing.to_string(), "missing PR tier (minimum 2)");
            assert_eq!(missing.downcast_ref::<Shortfall>().unwrap().minimum, 2);
            let low = check(&["tier-1".into()]).unwrap_err();
            let said = "PR tier 1 below minimum 2: add tier-2 to the PR. No change needs less";
            assert_eq!(low.to_string(), said);
            assert_eq!(low.downcast_ref::<Shortfall>().unwrap().actual, Some(1));
            assert_eq!(
                check(&["TIER-2".into()]).unwrap(),
                Assessment {
                    tier: 2,
                    review_receipt: true,
                    bar: None
                }
            );
        }
    }
    for bad in [
        example!("bad/bar-unknown"),
        example!("bad/gpt-review-waiver-true"),
        example!("bad/hosted-unknown"),
        example!("bad/left-out-without-processor"),
        example!("bad/no-overriders"),
        example!("bad/train-wait-zero"),
    ] {
        assert!(!schema::accepts("file.lander.landing.v1", &bad));
    }
}

#[test]
fn tier_paths_and_precedence() {
    let gate = Gate::read(
        &json!({"github":{"gate":{"demo":{
        "tier3_paths":["sensitive/"], "review_receipt":false, "tiers":{"3":{"review_receipt":true}},
        "owner_bar":true, "signoff_paths":["design/"]
    }}}, "landing":{"overriders":[]}}),
        "demo",
    )
    .unwrap();
    let ordinary = ["risk:ordinary".into()];
    let two = ["tier-2".into()];
    for (files, task, mut pr) in [
        (paths(["sensitive/x"]), ordinary.to_vec(), two.to_vec()),
        (
            paths([]),
            vec!["risk:low".into(), "TiEr-3".into(), "tier-1".into()],
            two.to_vec(),
        ),
        (paths([]), vec!["RISK:Sensitive".into()], two.to_vec()),
        (
            paths([]),
            vec!["risk:ordinary".into(), "risk-high".into()],
            two.to_vec(),
        ),
        (
            paths([]),
            ordinary.to_vec(),
            vec!["tier-2".into(), "Risk-High".into()],
        ),
    ] {
        assert!(
            gate.assess(&files, &labels(&task, &pr))
                .unwrap_err()
                .to_string()
                .contains("minimum 3")
        );
        pr.push("tier-3".into());
        assert_eq!(
            gate.assess(&files, &labels(&task, &pr)).unwrap(),
            Assessment {
                tier: 3,
                review_receipt: true,
                bar: None
            }
        );
    }
    assert_eq!(
        gate.assess(&paths(["Sensitive/x"]), &labels(&ordinary, &two))
            .unwrap(),
        Assessment {
            tier: 2,
            review_receipt: false,
            bar: None
        }
    );
    assert_eq!(
        gate.assess(&paths(["design/x"]), &labels(&ordinary, &two))
            .unwrap(),
        Assessment {
            tier: 2,
            review_receipt: true,
            bar: Some(Bar::Architect)
        }
    );
    let owner = Gate {
        bar: Bar::Owner,
        ..gate
    };
    assert_eq!(
        owner.assess(&paths([]), &labels(&ordinary, &two)).unwrap(),
        Assessment {
            tier: 2,
            review_receipt: false,
            bar: Some(Bar::Owner)
        }
    );
    for task in [
        vec![],
        vec!["risk:low".into(), "risk:sensitive".into()],
        vec!["risk:any".into()],
    ] {
        assert!(owner.assess(&paths([]), &labels(&task, &two)).is_err());
    }
}

fn demo_gate() -> Gate {
    let gate = json!({"tier3_paths":["contracts/","ci/"]});
    serde_json::from_value(gate).unwrap()
}

/// hgl-ai#7264: a fact for each case, with its text.
#[test]
fn a_tier_below_the_minimum_names_what_raised_it_and_what_clears_it() {
    let gate = demo_gate();
    let task = |extra: &str| labels(&["risk:ordinary".into(), extra.into()], &["tier-2".into()]);
    let none = paths(["src/a"]);
    let on = "risk-high on closing issue #9, until the owner removes it";
    let unknown = "unknown label history of PR #8, until the forge reads it whole";
    let mut closing = task("bug");
    closing.closing = vec![
        LabelHistory::default(),
        LabelHistory {
            high: Some(on.into()),
            ..Default::default()
        },
    ];
    let mut unread = task("bug");
    unread.pr.high = Some(unknown.into());
    let sensitive = labels(&["risk:sensitive".into()], &["tier-2".into()]);
    let one = "contracts/a in tier3_paths (contracts/), until the change leaves it out";
    let two =
        "contracts/a and 1 more in tier3_paths (contracts/), until the change leaves them out";
    let more = format!("{two}; ci/x in tier3_paths (ci/), until the change leaves it out");
    let risk = SENSITIVE_TASK;
    let label = "tier-3 on task #7, until it is removed";
    let several = paths(["src/a", "contracts/a", "contracts/b", "ci/x"]);
    for (files, labels, cause) in [
        (&paths(["src/a", "contracts/a"]), &task("bug"), one),
        (&several, &task("bug"), more.as_str()),
        (&none, &sensitive, risk),
        (&none, &task("Tier-3"), label),
        (&none, &closing, on),
        (&none, &unread, unknown),
        (&several, &sensitive, format!("{more}; {risk}").as_str()),
    ] {
        let why = gate.assess(files, labels).unwrap_err().to_string();
        let said = "PR tier 2 below minimum 3: add tier-3 to the PR, or clear each cause: ";
        assert_eq!(why, format!("{said}{cause}"));
        let mut missing = labels.clone();
        missing.pr.current.clear();
        let why = gate.assess(files, &missing).unwrap_err().to_string();
        let said = "missing PR tier (minimum 3): add tier-3 to the PR, or clear each cause: ";
        assert_eq!(why, format!("{said}{cause}"));
    }
    // Nothing raised it: a tier-2 label on the task asks for no more.
    let mut low = task("tier-2");
    low.pr.current = vec!["tier-1".into()];
    let why = gate.assess(&none, &low).unwrap_err().to_string();
    let said = "PR tier 1 below minimum 2: add tier-2 to the PR. No change needs less";
    assert_eq!(why, said);
    low.pr.current.clear();
    let why = gate.assess(&none, &low).unwrap_err().to_string();
    assert_eq!(why, "missing PR tier (minimum 2)");
}

#[test]
fn causes_that_do_not_fit_a_status_line_are_counted() {
    let gate = demo_gate();
    let mut many = labels(&["risk:sensitive".into()], &["tier-2".into()]);
    let high = |n: u64| format!("risk-high on closing issue #{n}, until the owner removes it");
    many.closing = (100..120)
        .map(|n| LabelHistory {
            high: Some(high(n)),
            ..Default::default()
        })
        .collect();
    let long = format!("contracts/{}", "a".repeat(600));
    let files = paths([long.as_str()]);
    let why = gate.assess(&files, &many).unwrap_err().to_string();
    assert_eq!(standing::line(&why).len(), why.chars().count(), "{why}");
    assert!(why.contains(": add tier-3 to the PR, "), "{why}");
    assert!(why.contains("aaa...aaa"), "{why}");
    // Each of the 22 is there whole or counted.
    let (shown, left) = why.rsplit_once("; ").unwrap();
    let left: usize = left.strip_suffix(" more").unwrap().parse().unwrap();
    let named = (100..120).filter(|n| shown.contains(&high(*n))).count();
    assert!(named > 0 && shown.contains("risk:sensitive on task #7, "));
    assert_eq!(2 + named + left, 22, "{why}");
    // The last cause needs no room for a count: it fills the line, or is one too long.
    let low = |last: usize| {
        let mut two = labels(&["risk:sensitive".into()], &["tier-2".into()]);
        two.pr.high = Some("x".repeat(last));
        let why = gate.assess(&paths(["src/a"]), &two).unwrap_err();
        why.to_string()
    };
    let room = standing::LINE - (low(1).len() - 1);
    assert_eq!(low(room).len(), standing::LINE);
    assert!(low(room).ends_with('x'));
    assert!(low(room + 1).ends_with("; 1 more"));
}

#[test]
fn a_path_is_masked_then_told_apart_then_shortened() {
    assert_ne!(shown("contracts/caf\u{e9}"), shown("contracts/caf\u{e8}"));
    assert_eq!(shown("contracts/caf\u{e9}"), "contracts/caf\\u{e9}");
    assert_eq!(shown("contracts/a b"), "contracts/a b");
    let long = shown(&format!("contracts/{}/end.json", "\u{e9}".repeat(600)));
    assert!(long.len() <= 120 && long.is_ascii(), "{long}");
    let (start, end) = long.split_once("...").unwrap();
    assert!(
        start.ends_with("\\u{e9}") && end.starts_with("\\u{e9}"),
        "{long}"
    );
    assert!(end.ends_with("/end.json"), "{long}");
    // The secret lies across either cut.
    let secret = format!("ghp_{}", "S3cret".repeat(6));
    for lead in 30..130 {
        for tail in [20, 40, 200] {
            let path = format!("{}/{secret}/{}", "x".repeat(lead), "y".repeat(tail));
            let said = shown(&path);
            assert!(!said.contains("ghp_") && !said.contains("S3c"), "{said}");
        }
    }
}

/// The coordinator's `for_routing` has to give the same tier, receipt and bar. No test of
/// that unit reads this table yet: its half is a change of its own, still owed under
/// #3267. It raises a tier label that is `below` by itself. Here such a label leaves the
/// tier unknown, and then the review is required.
#[test]
fn the_review_requirement_follows_the_table() {
    let table: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/review-receipt.json")).unwrap();
    let cases = table["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let row = &table["gates"][case["gate"].as_str().unwrap()];
        let file = json!({"github":{"gate":{"demo":row}},"landing":{"overriders":[]}});
        let gate = Gate::read(&file, "demo").unwrap();
        let names = |key: &str| serde_json::from_value::<Vec<String>>(case[key].clone()).unwrap();
        let files = paths([case["path"].as_str().unwrap()]);
        let found = gate.assess(&files, &labels(&names("issue"), &names("pr")));
        if case["below"] == true {
            let found = found.unwrap_err();
            let below = found.downcast_ref::<Shortfall>().unwrap();
            assert_eq!(json!(below.minimum), case["tier"], "{case}");
            let why = found.to_string();
            assert!(
                why.contains(&format!("below minimum {}", case["tier"])),
                "{case}: {why}"
            );
            continue;
        }
        let expected = Assessment {
            tier: serde_json::from_value(case["tier"].clone()).unwrap(),
            review_receipt: case["review_receipt"].as_bool().unwrap(),
            bar: serde_json::from_value(case["bar"].clone()).unwrap(),
        };
        assert_eq!(found.unwrap(), expected, "{case}");
    }
}

/// hgl-ai#7707: the floor counts what a closing issue was, and its error carries it.
#[test]
fn a_closing_issue_once_sensitive_sets_tier_three() {
    let file = json!({"github":{"gate":{"demo":{"tier3_paths":[]}}},"landing":{"overriders":[]}});
    let gate = Gate::read(&file, "demo").unwrap();
    let once = "risk:sensitive earlier on closing issue #9, which no removal clears";
    let assess = |sensitive: bool, pr: &[&str]| {
        let pr: Vec<_> = pr.iter().map(|l| l.to_string()).collect();
        let mut labels = labels(&["risk:ordinary".into()], &pr);
        labels.closing = vec![LabelHistory {
            current: vec!["risk:ordinary".into()],
            sensitive: sensitive.then(|| once.into()),
            ..Default::default()
        }];
        gate.assess(&paths(["src/a"]), &labels)
    };
    let below = |found: Result<Assessment>| -> Shortfall { found.unwrap_err().downcast().unwrap() };
    for (sensitive, pr, actual, minimum) in [
        (false, &[][..], None, 2),
        (false, &["tier-1"], Some(1), 2),
        (true, &[], None, 3),
        (true, &["tier-2"], Some(2), 3),
    ] {
        let causes = sensitive.then(|| once.to_owned()).into_iter().collect();
        let expected = Shortfall {
            actual,
            minimum,
            causes,
        };
        assert_eq!(below(assess(sensitive, pr)), expected);
    }
    assert_eq!(assess(false, &["tier-2"]).unwrap().tier, 2);
    assert_eq!(assess(true, &["tier-3"]).unwrap().tier, 3);
    // Without the task's risk there is no minimum to state.
    let none = gate.assess(&paths(["src/a"]), &labels(&[], &[]));
    assert!(!none.unwrap_err().is::<Shortfall>());
}

/// An event that showed `risk:sensitive` counts after a later one without it.
#[test]
fn a_sensitive_risk_once_shown_by_an_event_is_kept() {
    let (t, mut events) = fixture();
    events[0].body["names"] = json!(["risk:ordinary"]);
    events[0].body["labels"] = json!([1]);
    assert!(facts::seen(t, &events).unwrap().sensitive.is_empty());
    let shown = next(&mut events, 0);
    shown.body["names"] = json!(["Risk:Sensitive"]);
    next(&mut events, 0);
    let seen = facts::seen(t, &events).unwrap();
    assert_eq!(seen.sensitive, [(t.repo.to_owned(), t.issue)].into());
    assert!(seen.high.is_empty());
}

fn decode(bytes: &[u8], seq: u64) -> Message {
    Message::decode(bytes, Place::new("EVT", seq)).unwrap()
}

fn fixture() -> (Target<'static>, Vec<Message>) {
    let issue = decode(
        include_bytes!("../../../../contracts/forge/evt.forge.issue.v1.examples/ok/labelled.json"),
        1,
    );
    let mut pr = decode(
        include_bytes!("../../../../contracts/forge/evt.forge.pr.v1.examples/ok/labelled.json"),
        2,
    );
    pr.body["names"] = json!(["tier-2"]);
    let mut opened = decode(
        include_bytes!(
            "../../../../contracts/forge/evt.forge.pr.v1.examples/ok/opened-with-files.json"
        ),
        3,
    );
    opened.body["files"] = json!([]);
    opened.env.about.as_mut().unwrap().issue = Some(2385);
    let read = decode(
        include_bytes!("../../../../contracts/forge/evt.forge.pr.v1.examples/ok/read.json"),
        4,
    );
    let target = Target {
        repo: "hgl-ai",
        issue: 2385,
        pr: 2410,
        head: "1f0d3c4b5a69788796a5b4c3d2e1f00112233445",
        main: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    };
    (target, vec![issue, pr, opened, read])
}

#[test]
fn only_complete_current_forge_facts_count() {
    let (target, events) = fixture();
    let check = |events: &[Message]| facts::seen(target, events);
    assert_eq!(check(&events).unwrap().stay, Stay::Opened);
    for i in 0..4 {
        let mut absent = events.to_vec();
        absent.remove(i);
        assert!(check(&absent).is_err());
    }
    let mut later = events[2].clone();
    later.env.id = "later".into();
    later.place.seq = 5;
    later.body["whole"] = json!(false);
    let mut replay = events.to_vec();
    replay.insert(0, later);
    assert!(check(&replay).is_err());
    replay[0].body["whole"] = json!(true);
    replay[0].env.about.as_mut().unwrap().head = Some("b".repeat(40));
    assert!(check(&replay).is_err());
    let mut bad = events.clone();
    bad[1].body["labels"] = json!([]);
    assert!(check(&bad).is_err());
    let mut stale = events.clone();
    stale[1].env.about.as_mut().unwrap().head = Some("b".repeat(40));
    assert!(check(&stale).is_err());
    let mut removed = events.to_vec();
    removed.push(decode(
        include_bytes!("../../../../contracts/forge/evt.forge.pr.v1.examples/ok/unlabelled.json"),
        5,
    ));
    assert!(check(&removed).unwrap().high.is_empty());
}

fn next(events: &mut Vec<Message>, index: usize) -> &mut Message {
    let mut m = events[index].clone();
    m.place.seq = events.len() as u64 + 1;
    m.env.id = format!("fresh-{}", m.place.seq);
    events.push(m);
    events.last_mut().unwrap()
}

fn push(events: &mut Vec<Message>, head: &str, push: u64) {
    let sync = next(events, 2);
    sync.env.about.as_mut().unwrap().head = Some(head.into());
    sync.body["kind"] = json!("pull-request-synchronized");
    sync.body["push"] = json!(push);
}

/// The forge's own webhook for a pull request that a Ready opened: no task
/// and no comparison (hgl-ai#3377).
fn bare_opening(events: &mut Vec<Message>) -> &mut Message {
    let bare = next(events, 2);
    bare.env.about.as_mut().unwrap().issue = None;
    let body = bare.body.as_object_mut().unwrap();
    body.remove("files");
    body.remove("whole");
    assert!(schema::accepts("evt.forge.pr.v1", &bare.body));
    bare
}

#[test]
fn a_bare_opening_at_the_same_head_keeps_the_comparison() {
    let (t, events) = fixture();
    let check = |events: &[Message]| facts::seen(t, events);
    // After the bound opening, before its read or after it.
    let mut late = events.clone();
    bare_opening(&mut late);
    assert_eq!(check(&late).unwrap().stay, Stay::Opened);
    let mut early = late.clone();
    early[3].place.seq = 5;
    early[4].place.seq = 4;
    assert_eq!(check(&early).unwrap().stay, Stay::Opened);
    // After the push that carries it.
    let mut pushed = events.clone();
    push(&mut pushed, t.head, 71);
    next(&mut pushed, 3);
    bare_opening(&mut pushed);
    assert_eq!(check(&pushed).unwrap().stay, Stay::Push(71));
    // One that carries a comparison still replaces it, whole or not.
    let mut cut = late.clone();
    next(&mut cut, 2).body["whole"] = json!(false);
    assert!(check(&cut).is_err());
    bare_opening(&mut cut);
    assert!(check(&cut).is_err());
    next(&mut cut, 2);
    assert!(check(&cut).is_ok());
    // A bare one supplies none: alone, at another head or after an edit.
    let mut alone = late.clone();
    alone.remove(2);
    assert!(check(&alone).is_err());
    let mut moved = events.clone();
    bare_opening(&mut moved).env.about.as_mut().unwrap().head = Some("b".repeat(40));
    assert!(check(&moved).is_err());
    let mut edited = events;
    next(&mut edited, 3).body = json!({"kind":"pull-request-edited","revision":{"updated_at":"2026-12-18T17:00:00Z","fingerprint":"a".repeat(64)}});
    bare_opening(&mut edited);
    next(&mut edited, 3);
    assert!(check(&edited).is_err());
}

#[test]
fn an_edit_of_the_text_alone_keeps_the_comparison_and_needs_a_new_read() {
    let (t, events) = fixture();
    let check = |events: &[Message]| facts::seen(t, events);
    let edited = |changed: Option<bool>| {
        let mut events = events.clone();
        let edit = next(&mut events, 3);
        edit.env.about.as_mut().unwrap().issue = None;
        edit.body = json!({"kind":"pull-request-edited","revision":{"updated_at":"2026-12-18T17:00:00Z","fingerprint":"a".repeat(64)}});
        if let Some(changed) = changed {
            edit.body["base_changed"] = json!(changed);
        }
        assert!(schema::accepts("evt.forge.pr.v1", &edit.body));
        events
    };
    let mut text = edited(Some(false));
    let why = check(&text).unwrap_err().to_string();
    assert_eq!(why, "missing current PR read");
    next(&mut text, 3);
    assert_eq!(check(&text).unwrap().stay, Stay::Opened);
    // A title can have made it a draft.
    next(&mut text, 3).body["draft"] = json!(true);
    assert_eq!(check(&text).unwrap_err().to_string(), "draft PR");
    for changed in [Some(true), None] {
        let mut base = edited(changed);
        next(&mut base, 3);
        let why = check(&base).unwrap_err().to_string();
        assert_eq!(why, "missing current PR comparison", "{changed:?}");
        next(&mut base, 2);
        assert!(check(&base).is_ok());
    }
}

#[test]
fn draft_and_binding_are_independent_current_observations() {
    let (t, mut events) = fixture();
    let check = |events: &[Message]| facts::seen(t, events);
    // An early read can precede the binding but cannot supply one.
    events[3].place.seq = 3;
    events[2].place.seq = 4;
    assert!(check(&events).is_ok());
    events[2].env.about.as_mut().unwrap().issue = None;
    assert!(check(&events).is_err());
    events[2].env.about.as_mut().unwrap().issue = Some(t.issue + 1);
    assert!(check(&events).is_err());
    let (_, mut events) = fixture();
    for field in ["head", "pr", "issue", "repo", "draft", "sender"] {
        let mut bad = events.clone();
        let read = &mut bad[3];
        let a = read.env.about.as_mut().unwrap();
        match field {
            "head" => a.head = Some("b".repeat(40)),
            "pr" => a.pr = Some(t.pr + 1),
            "issue" => a.issue = Some(t.issue + 1),
            "repo" => a.repo = Some("other".into()),
            "draft" => read.body["draft"] = json!(null),
            "sender" => read.env.sender = "tester".into(),
            _ => unreachable!(),
        }
        assert!(check(&bad).is_err(), "{field}");
    }
    next(&mut events, 3).body["draft"] = json!(true);
    assert!(check(&events).is_err());
    next(&mut events, 3);
    assert!(check(&events).is_ok());
    next(&mut events, 3).body["draft"] = json!(true);
    assert!(check(&events).is_err());
    let originals = crate::evidence::complete_originals(&events, &[]).unwrap();
    let (_, draft) = facts::bound(t, &originals).unwrap();
    assert!(draft);
    assert!(
        facts::bound(
            Target {
                issue: t.issue + 1,
                ..t
            },
            &originals
        )
        .is_err()
    );
    assert!(
        facts::bound(
            Target {
                head: &"c".repeat(40),
                ..t
            },
            &originals
        )
        .is_err()
    );
    // Replaying the earlier non-draft read cannot reopen the gate.
    let mut old = events[3].clone();
    old.place.seq = 8;
    events.push(old);
    assert!(check(&events).is_err());
    next(&mut events, 3);
    assert!(check(&events).is_ok());
    let edit = next(&mut events, 3);
    edit.body = json!({"kind":"pull-request-edited","revision":{"updated_at":"2026-12-18T17:00:00Z","fingerprint":"a".repeat(64)}});
    assert!(check(&events).is_err());
    next(&mut events, 3);
    assert!(check(&events).is_err());
    next(&mut events, 2);
    assert!(check(&events).is_ok());
    let close = next(&mut events, 3);
    close.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-18T17:00:00Z"});
    assert!(check(&events).is_err());
}

#[test]
fn returning_head_requires_a_fresh_pair_in_either_order() {
    for read_first in [false, true] {
        let (t, mut events) = fixture();
        let other = "b".repeat(40);
        push(&mut events, &other, 71);
        next(&mut events, 3).env.about.as_mut().unwrap().head = Some(other);
        for stale in [70, 71] {
            let mut replay = events.clone();
            push(&mut replay, t.head, stale);
            next(&mut replay, 3);
            assert!(facts::seen(t, &replay).is_err());
        }
        if read_first {
            next(&mut events, 3);
        } else {
            push(&mut events, t.head, 72);
        }
        assert!(facts::seen(t, &events).is_err());
        let mut replay = events[if read_first { 2 } else { 3 }].clone();
        replay.place.seq = 8;
        events.push(replay);
        assert!(facts::seen(t, &events).is_err());
        if read_first {
            push(&mut events, t.head, 72);
        } else {
            next(&mut events, 3);
        }
        assert!(facts::seen(t, &events).is_ok());
    }
}

#[test]
fn a_reopen_needs_a_new_push_and_read_and_preserves_risk() {
    let (t, mut events) = fixture();
    let check = |events: &[Message]| facts::seen(t, events);
    let high = Issues::from([(t.repo.to_owned(), t.pr)]);
    push(&mut events, t.head, 71);
    next(&mut events, 3);
    next(&mut events, 1).body["names"] = json!(["risk-high"]);
    assert_eq!(check(&events).unwrap().high, high);
    let close = next(&mut events, 3);
    close.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-18T17:00:00Z"});
    let mut merged = events.clone();
    merged.last_mut().unwrap().body = decode(
        include_bytes!("../../../../contracts/forge/evt.forge.pr.v1.examples/ok/merged.json"),
        8,
    )
    .body;
    // Redelivery of the original open and a historical push do not reopen.
    let mut old = events[2].clone();
    old.place.seq = 9;
    events.push(old);
    push(&mut events, t.head, 72);
    next(&mut events, 1);
    next(&mut events, 3);
    assert!(check(&events).is_err());

    next(&mut events, 2);
    for stale in [71, 72] {
        let mut replay = events.clone();
        push(&mut replay, t.head, stale);
        next(&mut replay, 1);
        next(&mut replay, 3);
        assert!(check(&replay).is_err());
    }
    for read_first in [false, true] {
        let mut fresh = events.clone();
        if read_first {
            next(&mut fresh, 3);
        }
        push(&mut fresh, t.head, 73);
        let mut missing = fresh.clone();
        next(&mut missing, 1);
        assert_eq!(check(&missing).is_ok(), read_first);
        if !read_first {
            next(&mut fresh, 3);
        }
        next(&mut fresh, 1);
        for _ in 0..2 {
            let seen = check(&fresh).unwrap();
            assert_eq!((seen.stay, &seen.high), (Stay::Push(73), &high));
            fresh.reverse();
        }
    }
    next(&mut merged, 2);
    push(&mut merged, t.head, 73);
    next(&mut merged, 1);
    next(&mut merged, 3);
    assert!(check(&merged).is_err());
}

#[test]
fn risk_high_survives_omission_push_redelivery_and_restart_per_subject() {
    let gate = Gate::read(
        &json!({"github":{"gate":{"demo":{
        "tier3_paths":[], "tiers":{"2":{"review_receipt":false},"3":{"review_receipt":true}}
    }}}, "landing":{"overriders":[]}}),
        "demo",
    )
    .unwrap();
    let files = paths(["docs/a"]);
    for (issue_high, pr_high) in [(true, false), (false, true), (true, true)] {
        let (mut t, mut events) = fixture();
        // As the document has them, with what the events showed.
        let assess = |seen: &Seen, tier: &str| {
            let mut labels = labels(&["risk:ordinary".into()], &[tier.into()]);
            let high = |n| {
                let shown = seen.high.contains(&(t.repo.into(), n));
                shown.then(|| "risk-high".into())
            };
            labels.issue.high = high(t.issue);
            labels.pr.high = high(t.pr);
            gate.assess(&files, &labels)
        };
        let first = facts::seen(t, &events).unwrap();
        assert!(!assess(&first, "tier-2").unwrap().review_receipt);
        let expected: Issues = [(issue_high, t.issue), (pr_high, t.pr)]
            .into_iter()
            .filter(|(high, _)| *high)
            .map(|(_, n)| (t.repo.to_owned(), n))
            .collect();
        for (index, high) in [(0, issue_high), (1, pr_high)] {
            if high {
                let raised = next(&mut events, index);
                raised.body["names"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!("RISK-HIGH"));
                raised.body["labels"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!(99));
            }
            next(&mut events, index);
        }
        let raised = facts::seen(t, &events).unwrap();
        assert_eq!(raised.high, expected);
        assert!(
            assess(&raised, "tier-2")
                .unwrap_err()
                .to_string()
                .contains("minimum 3")
        );

        t.head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        push(&mut events, t.head, 71);
        for i in [1, 3] {
            next(&mut events, i).env.about.as_mut().unwrap().head = Some(t.head.into());
        }
        let mut lost = events.clone();
        lost.remove(4);
        assert!(
            facts::seen(t, &lost)
                .err()
                .unwrap()
                .to_string()
                .contains("incomplete EVT history")
        );
        let raised = facts::seen(t, &events).unwrap();
        assert!(assess(&raised, "tier-2").is_err());
        let last_label = events.len() - 2;
        next(&mut events, last_label).body["names"] = json!(["tier-3"]);
        let mut old = events[last_label].clone();
        old.place.seq = events.len() as u64 + 1;
        events.push(old);
        // Restart from the retained stream in arbitrary delivery order.
        events.reverse();
        let restored = facts::seen(t, &events).unwrap();
        assert_eq!(restored.high, expected);
        assert_eq!(
            assess(&restored, "tier-3").unwrap(),
            Assessment {
                tier: 3,
                review_receipt: true,
                bar: None
            }
        );
    }
}

mod visits {
    use super::*;

    fn initial() -> (Target<'static>, Vec<Message>) {
        let (t, mut events) = fixture();
        events[2].body["kind"] = json!("pull-request-synchronized");
        events[2].body["push"] = json!(71);
        events[3].body["unresolved"] = json!(0);
        events[3].env.about.as_mut().unwrap().issue = Some(t.issue);
        (t, events)
    }

    fn count(events: &mut Vec<Message>, head: &str) {
        let seq = events.len() as u64 + 1;
        let mut snapshot = decode(
            include_bytes!(
                "../../../../contracts/forge/evt.forge.review.v1.examples/ok/threads-resolved.json"
            ),
            seq,
        );
        snapshot.env.id = format!("threads-{seq}");
        snapshot.env.about.as_mut().unwrap().head = Some(head.into());
        events.push(snapshot);
    }

    #[test]
    fn carry_tracks_the_first_observation_and_every_intervening_head() {
        let (t, mut events) = initial();
        let b = "b".repeat(40);
        let c = "c".repeat(40);
        let x = "d".repeat(40);
        count(&mut events, &b);
        push(&mut events, &b, 72);
        for gap in ["none", "label", "threads", "unknown"] {
            let mut rows = events.clone();
            match gap {
                "label" => next(&mut rows, 1).env.about.as_mut().unwrap().head = Some(x.clone()),
                "threads" => count(&mut rows, &x),
                "unknown" => {
                    push(&mut rows, &x, 73);
                    rows.last_mut().unwrap().env.about.as_mut().unwrap().head = None;
                }
                _ => {}
            }
            push(&mut rows, &c, 74);
            next(&mut rows, 3).env.about.as_mut().unwrap().head = Some(c.clone());
            let path = [c.as_str(), b.as_str(), t.head];
            let originals: Vec<_> = rows.iter().collect();
            let visit = carry_visit(Target { head: &c, ..t }, &originals, &path);
            assert_eq!(visit, (gap == "none").then_some((3, 5)), "{gap}");
        }
    }

    fn counted() -> (Target<'static>, Vec<Message>) {
        let (t, mut events) = initial();
        // Deliver the count before the push, retaining the fixture indices.
        count(&mut events, t.head);
        events[4].place.seq = 3;
        events[2].place.seq = 4;
        events[3].place.seq = 5;
        (t, events)
    }

    // Stop at each publication. Restart from the original places even when
    // the delivery order is reversed.
    fn check(t: Target<'_>, events: &[Message], eligible: bool) {
        let gate = Gate::read(
            &json!({"github":{"gate":{"demo":{
            "tier3_paths":[], "tiers":{"2":{"review_receipt":false},"3":{"review_receipt":true}}
        }}}, "landing":{"overriders":[]}}),
            "demo",
        )
        .unwrap();
        let mut replay = events.to_vec();
        replay.sort_by_key(|m| m.place.seq);
        for _ in 0..2 {
            let now = labels(&["risk:ordinary".into()], &["tier-2".into()]);
            let decision =
                facts::seen(t, &replay).and_then(|_| gate.assess(&paths(["src/a"]), &now));
            if eligible {
                assert_eq!(
                    decision.unwrap(),
                    Assessment {
                        tier: 2,
                        review_receipt: false,
                        bar: None
                    }
                );
            } else {
                assert!(
                    decision.is_err(),
                    "unexpected waiver after {} events: {decision:?}",
                    events.len()
                );
            }
            replay.reverse();
        }
    }

    #[test]
    fn count_alone_can_end_a_visit_but_cannot_establish_the_return() {
        let (t, mut events) = counted();
        check(t, &events, true);
        count(&mut events, &"b".repeat(40));
        check(t, &events, false);
        let mut uncertain = events.clone();
        uncertain.last_mut().unwrap().body["blocking"] = Value::Null;
        count(&mut uncertain, t.head);
        check(t, &uncertain, false);
        count(&mut events, t.head);
        check(t, &events, false);
        next(&mut events, 3);
        push(&mut events, t.head, 71);
        check(t, &events, false);
    }

    #[test]
    fn thread_snapshots_allow_a_fresh_pair_in_either_order() {
        for read_first in [false, true] {
            let (t, mut events) = counted();
            let other = "b".repeat(40);
            count(&mut events, &other);
            push(&mut events, &other, 72);
            count(&mut events, t.head);
            if read_first {
                next(&mut events, 3);
            } else {
                push(&mut events, t.head, 73);
            }
            check(t, &events, false);
            if read_first {
                push(&mut events, t.head, 73);
            } else {
                next(&mut events, 3);
            }
            check(t, &events, true);
            // A redelivery of the original count at B is not a new move.
            let mut replay = events[5].clone();
            replay.place.seq = events.len() as u64 + 1;
            events.push(replay);
            check(t, &events, true);
        }
    }

    #[test]
    fn delayed_reviews_and_unrelated_counts_do_not_move_the_head() {
        let (t, mut events) = counted();
        let other = "b".repeat(40);
        let mut review = decode(
            include_bytes!(
                "../../../../contracts/forge/evt.forge.review.v1.examples/ok/changes.json"
            ),
            6,
        );
        review.env.about.as_mut().unwrap().head = Some(other.clone());
        events.push(review);
        count(&mut events, &other);
        events[6].env.about.as_mut().unwrap().pr = Some(t.pr + 1);
        count(&mut events, &other);
        events[7].env.sender = "tester".into();
        count(&mut events, &other);
        events[8].env.about.as_mut().unwrap().repo = Some("other".into());
        check(t, &events, true);
    }

    #[test]
    fn a_read_after_an_unknown_push_may_belong_to_that_push() {
        let (t, mut events) = initial();
        push(&mut events, &"b".repeat(40), 72);
        push(&mut events, t.head, 73);
        events.last_mut().unwrap().env.about.as_mut().unwrap().head = None;
        next(&mut events, 3);
        push(&mut events, t.head, 75);
        check(t, &events, false);
        next(&mut events, 3).body["draft"] = json!(true);
        check(t, &events, false);
        next(&mut events, 3);
        check(t, &events, true);
    }

    #[test]
    fn same_sha_new_push_needs_another_read_even_without_an_intervening_head() {
        for labels_changed in [false, true] {
            let (t, mut events) = initial();
            check(t, &events, true);
            if labels_changed {
                next(&mut events, 1).env.about.as_mut().unwrap().head = Some("b".repeat(40));
                next(&mut events, 1);
                check(t, &events, false);
            }
            push(&mut events, t.head, 73);
            check(t, &events, false);
            let mut old = events[3].clone();
            old.place.seq = events.len() as u64 + 1;
            events.push(old);
            check(t, &events, false);
            next(&mut events, 3).body["draft"] = json!(true);
            check(t, &events, false);
            next(&mut events, 3);
            check(t, &events, true);
            // A supplemental binding for this very push does not move it.
            push(&mut events, t.head, 73);
            check(t, &events, true);
        }
    }

    /// The designer's read as `contract_read` wants it: the decision, which
    /// answers EVT `trigger`, and then the turn with the done.
    fn read_contract(t: Target<'_>, events: &mut Vec<Message>, trigger: usize) {
        let head = t.head;
        let about = json!({"repo":t.repo,"issue":t.issue,"pr":t.pr,"head":head});
        let seat = json!({"kind":"topic","name":"designer","repo":t.repo,"issue":t.issue});
        let note = json!({"stream":"NOTE","seq":19,"id":"note-read-1",
            "time":"20261219T145900Z"});
        let mut done = about.clone();
        done["step"] = json!("read-1");
        done["ask"] = json!("note-read-1");
        let turn = |phase: &str| {
            json!({"phase":phase,"id":"turn-1","host":"host-a","seat":seat,
                "outcome":"clean","can_write":false,"notes":[{"id":"note-read-1","seq":19}]})
        };
        let decision = json!({"trigger":trigger,"rule":"contract-read","action":"forward",
            "to":"designer","reason":"a contract change","candidates":[],"state":"applied",
            "note":note});
        for (id, kind, sender, about, body) in [
            (
                "read-1",
                "evt.coordinator.decision",
                "coordinator",
                &about,
                decision,
            ),
            (
                "started",
                "evt.bridge.turn",
                "bridge.host-a",
                &about,
                turn("started"),
            ),
            (
                "done",
                "evt.roles.done",
                "bridge.host-a",
                &done,
                json!({"text":"read"}),
            ),
            (
                "ended",
                "evt.bridge.turn",
                "bridge.host-a",
                &about,
                turn("ended"),
            ),
        ] {
            let mut env = json!({"id":id,"kind":kind,"v":2,"time":"20261219T150000Z",
                "sender":sender,"about":about});
            if id == "done" {
                env["seat_parts"] = seat.clone();
                env["role"] = json!("designer");
            }
            let bytes = serde_json::to_vec(&json!({"env":env,"body":body})).unwrap();
            events.push(decode(&bytes, events.len() as u64 + 1));
        }
    }

    /// Whether that read holds, as the gate judges it.
    fn assigned(
        t: Target<'_>,
        events: &[Message],
        trigger: usize,
        asked: Option<&crate::journal::Asked>,
    ) -> bool {
        let mut events = events.to_vec();
        read_contract(t, &mut events, trigger);
        let originals = crate::evidence::complete_originals(&events, &[]).unwrap();
        let seen = facts::from_originals(t, &originals).unwrap();
        let present = crate::contract_read::Present::of(&seen, asked);
        let designer = Some("designer");
        match crate::contract_read::check(t, &originals, present, designer, true, |_, _| false) {
            Ok(_) => true,
            Err(e) => {
                let e = e.to_string();
                assert!(e.contains("the coordinator's request"), "{e}");
                false
            }
        }
    }

    /// The branch goes A, B, A, and no push to B is published. The decision for
    /// the note of the first visit is on record only after the newer push.
    #[test]
    fn a_delayed_assignment_of_an_earlier_push_to_the_same_sha_does_not_count() {
        for told in [false, true] {
            let (t, mut events) = initial();
            let old = events.len();
            assert!(assigned(t, &events, old, None));
            if told {
                count(&mut events, &"b".repeat(40));
            }
            push(&mut events, t.head, 73);
            let back = events.len();
            next(&mut events, 3);
            for (trigger, holds) in [(old, false), (back - 1, false), (back, true)] {
                assert_eq!(assigned(t, &events, trigger, None), holds, "{trigger}");
            }
            // The same push told again begins no visit.
            push(&mut events, t.head, 73);
            assert!(assigned(t, &events, back, None));
            assert!(!assigned(t, &events, old, None));
        }
        let (t, mut events) = initial();
        let old = events.len();
        push(&mut events, t.head, 71);
        assert!(assigned(t, &events, old, None));
    }

    /// What the receiver said, with the EVT tail at `after`. `first`: the lander
    /// saw no other visit before.
    fn answered(after: usize, first: bool) -> crate::journal::Asked {
        let after = after as u64;
        crate::journal::Asked {
            receiver: "e".repeat(32),
            visit: "d".repeat(64),
            facts: "f".repeat(64),
            issues: vec![],
            after,
            trail: Vec::new(),
            moved: None,
            began: if first { 0 } else { after + 1 },
        }
    }

    #[test]
    fn a_late_look_counts_the_read_until_another_push_of_the_same_commit() {
        use hgl_ai_kit::Time;
        let at = |s| Time::from_timestamp(s, 0).unwrap();
        for (t, mut events) in [initial(), fixture()] {
            let mut ready = decode(
                include_bytes!(
                    "../../../../contracts/roles/evt.roles.ready.v1.examples/ok/ready.json"
                ),
                5,
            );
            ready.env.about = events[2].env.about.clone();
            events.push(ready);
            read_contract(t, &mut events, 5);
            let judge = |events: &[Message], moved, floor| {
                let mut events = events.to_vec();
                for m in &mut events {
                    let time = at(m.place.seq as i64);
                    m.place = m.place.clone().with_accepted_at(time);
                }
                let originals = crate::evidence::complete_originals(&events, &[]).unwrap();
                let seen = facts::from_originals(t, &originals).unwrap();
                let mut asked = answered(events.len(), false);
                asked.moved = Some((at(moved), floor));
                let present = crate::contract_read::Present::of(&seen, Some(&asked));
                crate::contract_read::check(
                    t,
                    &originals,
                    present,
                    Some("designer"),
                    true,
                    |_, _| false,
                )
            };
            // Ready at 5, request at 6. Observation only after the turn ended.
            assert!(judge(&events, 4, 0).is_ok());
            assert!(judge(&events, 5, 0).is_err());
            assert!(judge(&events, 4, 5).is_err());
            assert!(judge(&events, 7, 0).is_err());
            push(&mut events, t.head, 72);
            next(&mut events, 3);
            assert!(judge(&events, 4, 0).is_err());
        }
    }

    /// Only the receiver knows of the move. The lander asked it at `after`.
    #[test]
    fn a_delayed_assignment_from_before_a_move_that_no_event_told_of_does_not_count() {
        let (t, mut events) = initial();
        next(&mut events, 3);
        let after = events.len();
        next(&mut events, 3);
        let moved = answered(after, false);
        for (trigger, holds) in [(after - 1, false), (after, false), (after + 1, true)] {
            assert_eq!(assigned(t, &events, trigger, Some(&moved)), holds);
        }
        // The first visit that the lander saw can be older than its question.
        let first = answered(after, true);
        assert!(assigned(t, &events, after - 1, Some(&first)));
    }

    /// The lander knew an earlier visit, and then a push to A is told. The branch
    /// can go A, B, A before the lander asks again, and no event tells of it. So an
    /// assignment that answers that push, or what follows it, is not proved. One
    /// that answers an event after the lander asked is.
    #[test]
    fn a_told_push_does_not_prove_the_visit_that_the_lander_sees_later() {
        let (t, mut events) = initial();
        push(&mut events, &"b".repeat(40), 72);
        push(&mut events, t.head, 73);
        let pushed = events.len();
        next(&mut events, 3);
        let after = events.len();
        let seen = answered(after, false);
        for trigger in pushed..=after {
            assert!(assigned(t, &events, trigger, None));
            assert!(!assigned(t, &events, trigger, Some(&seen)), "{trigger}");
        }
        next(&mut events, 3);
        assert!(assigned(t, &events, after + 1, Some(&seen)));
    }

    /// hgl-ai#5682: on a first visit a request (and read) at or before the lander's
    /// visit `after` counts from the newest push that the events show. On a later
    /// visit it does not.
    #[test]
    fn a_first_visit_counts_a_read_from_before_the_lander_saw_the_visit() {
        let judge = |t: Target<'_>, events: &[Message], after: usize, first: bool| {
            let originals = crate::evidence::complete_originals(events, &[]).unwrap();
            let seen = facts::from_originals(t, &originals).unwrap();
            let asked = answered(after, first);
            let present = crate::contract_read::Present::of(&seen, Some(&asked));
            let designer = Some("designer");
            crate::contract_read::check(t, &originals, present, designer, true, |_, _| false)
        };
        // Opened PR with no later push (`seen.after == 0`).
        let (t, mut events) = fixture();
        let trigger = events.len();
        read_contract(t, &mut events, trigger);
        let asked_at = trigger + 1;
        for after in [asked_at, asked_at + 1, events.len()] {
            assert!(judge(t, &events, after, true).is_ok(), "first {after}");
            let e = judge(t, &events, after, false).unwrap_err().to_string();
            let want = format!(
                "the one at EVT {asked_at} is from before the branch's present visit, \
                 which counts after EVT {after}"
            );
            assert!(e.contains(&want), "{after}: {e}");
        }
        // A push on a first visit still excludes a read from before that push,
        // while admitting one from after it even if the lander noted the visit later.
        let (t, mut before_push) = initial();
        let old = before_push.len();
        read_contract(t, &mut before_push, old);
        push(&mut before_push, &"b".repeat(40), 72);
        push(&mut before_push, t.head, 73);
        next(&mut before_push, 3);
        assert!(judge(t, &before_push, before_push.len(), true).is_err());

        let (t, mut after_push) = initial();
        push(&mut after_push, &"b".repeat(40), 72);
        push(&mut after_push, t.head, 73);
        let pushed = after_push.len();
        next(&mut after_push, 3);
        read_contract(t, &mut after_push, pushed);
        let after = after_push.len();
        assert!(judge(t, &after_push, after, true).is_ok());
        assert!(judge(t, &after_push, after, false).is_err());
    }

    #[test]
    fn an_unknown_push_head_cannot_restore_a_prior_visit() {
        let (t, mut events) = initial();
        push(&mut events, t.head, 72);
        events.last_mut().unwrap().env.about.as_mut().unwrap().head = None;
        next(&mut events, 3);
        push(&mut events, t.head, 71);
        check(t, &events, false);
        push(&mut events, t.head, 73);
        next(&mut events, 3);
        check(t, &events, true);
    }

    #[test]
    fn read_only_excursion_cannot_reinstate_the_old_push() {
        let (t, mut events) = initial();
        next(&mut events, 3).env.about.as_mut().unwrap().head = Some("b".repeat(40));
        next(&mut events, 3);
        check(t, &events, false);
        push(&mut events, t.head, 71);
        check(t, &events, false);
        next(&mut events, 3);
        check(t, &events, false);
    }

    #[test]
    fn only_a_later_push_can_establish_the_return() {
        for read_first in [false, true] {
            let (t, mut events) = initial();
            push(&mut events, &"b".repeat(40), 72);
            let mut open = events.clone();
            next(&mut open, 2).body =
                json!({"kind":"pull-request-opened","whole":true,"files":["src/a"]});
            next(&mut open, 3);
            check(t, &open, false);
            if read_first {
                next(&mut events, 3);
            } else {
                push(&mut events, t.head, 73);
            }
            check(t, &events, false);
            if read_first {
                push(&mut events, t.head, 73);
            } else {
                next(&mut events, 3);
            }
            check(t, &events, true);
        }
    }
}

#[test]
fn a_units_scope_checks_exact_files_and_directory_boundaries() {
    let scope = ["units/demo/", "contracts/one.json"];
    assert!(
        check_scope(
            &scope,
            &paths(["units/demo/src/lib.rs", "contracts/one.json"])
        )
        .is_ok()
    );
    for path in [
        "units/demo2/x",
        "contracts/one.json.bak",
        "units/demo/../other",
        "units/demo//x",
        "units/demo/x\\y",
    ] {
        assert!(check_scope(&scope, &paths([path])).is_err());
    }
    for invalid in [&[][..], &[""], &["/", "a"], &["units//"], &["a/", "../"]] {
        assert!(check_scope(invalid, &paths([])).is_err());
    }
    assert!(check_scope(&[WHOLE], &paths(["src/lib.rs", "a"])).is_ok());
    for path in ["../a", "a//b", "a\\b"] {
        assert!(check_scope(&[WHOLE], &paths([path])).is_err());
    }
}

#[test]
fn question_label_defaults_and_replacements_apply_to_every_subject() {
    for subject in 0..3 {
        let assess = |configured: Option<&str>, name: &str| {
            let mut names = labels(&["risk:ordinary".into()], &["tier-2".into()]);
            names.closing.push(LabelHistory::default());
            let subject = match subject {
                0 => &mut names.issue,
                1 => &mut names.pr,
                _ => &mut names.closing[0],
            };
            subject.current.push(name.into());
            let mut value = json!({"tier3_paths":[]});
            if let Some(config) = configured {
                value["owner_question_labels"] = serde_json::from_str(config).unwrap();
            }
            let gate: Gate = serde_json::from_value(value).unwrap();
            let tier = gate.assess(&paths(["docs/a"]), &names)?;
            assert_eq!(tier.tier, 2);
            gate.check_questions(&names)
        };
        assert!(
            assess(None, "Needs-Owner")
                .unwrap_err()
                .to_string()
                .contains("owner-question label")
        );
        assert!(assess(Some("[]"), "needs-owner").is_ok());
        let custom = Some(r#"["decision","Ask-Owner"]"#);
        assert!(assess(custom, "needs-owner").is_ok());
        assert!(assess(custom, "ask-owner").is_err());
    }
}
