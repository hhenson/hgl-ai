use super::*;
use futures::StreamExt;
use hgl_ai_kit::{Clock, Place, ScriptedClock, hub::memory::MemoryHub};
use std::sync::{Arc, LazyLock};

const HEAD: &str = "a1f03c5b7d9e2f4a6b8c0d1e3f5a7b9c1d2e4f60";

/// The contract's good examples as the build read them (build.rs). A tester has no checkout.
static EXAMPLES: LazyLock<BTreeMap<String, Value>> = LazyLock::new(|| {
    let text = include_str!(concat!(env!("OUT_DIR"), "/risk-examples.json"));
    serde_json::from_str(text).unwrap()
});

fn target() -> Target<'static> {
    Target {
        repo: "demo",
        issue: 12,
        pr: 40,
        head: HEAD,
        main: "",
    }
}

fn example(name: &str) -> Value {
    EXAMPLES[name].clone()
}

impl At {
    pub(crate) fn with_closing_issue() -> Self {
        let doc = example("asked-for-a-landing");
        let read = &doc["read"];
        Self {
            gap: None,
            key: key("demo", 40).unwrap(),
            revision: Revision(1),
            issues: within(read, "acme/demo", 40).collect(),
            others: others(read, "acme/demo").unwrap(),
        }
    }
}

fn all_issues() -> Issues {
    [("demo", 41), ("demo", 43), ("tools", 12)]
        .map(|(repo, n)| (repo.to_owned(), n))
        .into()
}

pub(crate) fn opened_read() -> Read<'static> {
    static ISSUES: LazyLock<Issues> = LazyLock::new(all_issues);
    static SEEN: Seen = Seen {
        high: Issues::new(),
        sensitive: Issues::new(),
        stay: Stay::Opened,
        after: 0,
    };
    Read {
        events: &[],
        issues: &ISSUES,
        seen: &SEEN,
    }
}

fn judged(doc: &Value, stay: Stay, high: &[(&str, u64)], events: &[Message]) -> Result<Labels> {
    let high = high.iter().map(|(repo, n)| (short(repo), *n)).collect();
    let seen = Seen {
        high,
        sensitive: Issues::new(),
        stay,
        after: 0,
    };
    let mut issues = all_issues();
    issues.extend(named(doc));
    let now = Read {
        events,
        issues: &issues,
        seen: &seen,
    };
    judge(doc, target(), "acme/demo", &now)
}

fn plain(doc: &Value) -> Result<Labels> {
    judged(doc, Stay::Opened, &[], &[])
}

fn any_high(labels: &Labels) -> bool {
    let all = [&labels.issue, &labels.pr].into_iter();
    all.chain(&labels.closing).any(|s| s.high.is_some())
}

/// Every example of the contract, by what this reader makes of it.
#[test]
fn each_contract_example_is_read_or_gives_no_credit() {
    let mut read = BTreeMap::new();
    for (name, doc) in EXAMPLES.iter() {
        let push = doc["read"]["visit"]["push"].as_u64();
        let stay = push.map_or(Stay::Opened, Stay::Push);
        let said = match judged(doc, stay, &[], &[]) {
            Ok(labels) if any_high(&labels) => "high",
            Ok(_) => "clear",
            Err(_) => "none",
        };
        read.insert(name, said);
    }
    let of = |said: &str| {
        let named = read.iter().filter(|(_, s)| **s == said);
        named.map(|(n, _)| n.as_str()).collect::<Vec<_>>()
    };
    assert_eq!(
        of("clear"),
        [
            "asked-for-a-landing",
            "asked-for-routing",
            "back-at-the-head-after-a-push",
            "closes-nothing",
            "closing-issue-was-moved",
            "closing-reference-is-a-pull-request",
            "foreign-issue-cleared-by-the-owner",
            "removed-before-this-hub-existed",
            "removed-by-the-owner",
            "seen-label-removed-by-the-owner-since",
            "task-12-pr-40",
            "tied-times-greatest-id-wins",
        ]
    );
    assert_eq!(
        of("none"),
        [
            "closing-issue-missing",
            "closing-set-not-known",
            "first-attempt",
            "history-not-read-refreshing",
            "linked-issue-changed-refreshing",
            "linked-issue-high-by-a-webhook",
            "no-task-bound",
            "removal-read-by-a-discarded-attempt",
            "risk-seen-then-no-trace-restarted",
            "seen-again-after-a-removal-that-the-last-read-lost",
            "seen-by-a-webhook-with-its-order",
            "seen-label-did-not-fit",
            "seen-label-did-not-fit-with-its-order",
            "task-high-before-the-first-read",
            "visit-not-known",
        ]
    );
    assert_eq!(
        read.len(),
        of("clear").len() + of("none").len() + of("high").len()
    );
}

/// v2: landing_uses_explicit_and_linked_issues_without_pr_fallback.
#[test]
fn landing_uses_explicit_and_linked_issues_without_pr_fallback() {
    let doc = example("second-closing-issue-high");
    let labels = plain(&doc).unwrap();
    assert!(any_high(&labels) && labels.issue.high.is_none() && labels.pr.high.is_none());
    assert!(labels.subjects.contains(&("demo".into(), 41)));
    // The task counts by itself, also where the change closes nothing.
    let mut alone = example("closes-nothing");
    for s in alone["read"]["subjects"].as_array_mut().unwrap() {
        if s["number"] == 12 {
            s["labels"]["names"] = json!(["Risk-High"]);
            s["transitions"]["latest"] = json!([]);
        }
    }
    assert!(plain(&alone).unwrap().issue.high.is_some());
    // The pull request's own number is never its task.
    alone["read"]["task"] = Value::Null;
    alone["read"]["complete"] = json!(false);
    let why = plain(&alone).unwrap_err().to_string();
    assert_eq!(why, "risk evidence without the task");
}

/// hgl-ai#3446: each closing issue by where it is now, the task apart.
#[test]
fn every_closing_issue_but_the_task_is_named() {
    let of = |doc: &Value| others(&doc["read"], "acme/demo").unwrap();
    for (name, closed) in [
        ("closes-nothing", vec![]),
        ("closing-reference-is-a-pull-request", vec![]),
        ("asked-for-a-landing", vec!["#41"]),
        ("closing-issue-was-moved", vec!["acme/tools#5"]),
    ] {
        assert_eq!(of(&example(name)), closed, "{name}");
    }
    // The task moved: its old and its new name are one issue.
    let mut doc = example("closes-nothing");
    let id = |repo: &str, n: u64| json!({"full_repo":repo,"number":n});
    let now = id("acme/tools", 5);
    doc["read"]["task"]["to"] = now.clone();
    doc["read"]["closing"]["references"] = json!([
        {"named":id("acme/demo", 12),"is":"issue","to":now},
        {"named":now,"is":"issue","to":now},
    ]);
    assert!(of(&doc).is_empty());
}

/// hgl-ai#7707: a second closing issue was `risk:sensitive` and is ordinary now.
#[test]
fn a_closing_issue_that_was_sensitive_once_still_counts() {
    let mut base = example("asked-for-a-landing");
    for s in base["read"]["subjects"].as_array_mut().unwrap() {
        if s["number"] == 41 {
            s["labels"]["names"] = json!(["risk:ordinary"]);
            s["transitions"]["latest"] = json!([]);
        }
    }
    let sensitive = |doc: &Value| {
        let labels = plain(doc).unwrap();
        assert!(!any_high(&labels) && labels.issue.sensitive.is_none());
        assert!(labels.pr.sensitive.is_none());
        labels.closing[0].sensitive.clone()
    };
    let said = |when: &str| {
        let on = "closing issue #41, which no removal clears";
        Some(format!("risk:sensitive {when} {on}"))
    };
    assert_eq!(sensitive(&base), None);
    let mut on = base.clone();
    on["read"]["subjects"][2]["labels"]["names"] = json!(["Risk:Sensitive"]);
    assert_eq!(sensitive(&on), said("on"));
    // Nobody takes it back, the owner neither.
    for owner in [true, false] {
        let mut doc = base.clone();
        doc["read"]["subjects"][2]["transitions"]["latest"] = json!([{
            "label":"Risk:Sensitive","action":"removed","id":9,
            "at":"2026-12-21T12:00:00Z","actor":{"id":8,"login":"who","owner":owner}}]);
        assert_eq!(sensitive(&doc), said("earlier on"), "{owner}");
    }
    let mut kept = base.clone();
    let row = json!({"full_repo":"acme/demo","number":41,"label":"risk:sensitive"});
    kept["seen"] = json!({"labels":[row],"whole":true});
    assert_eq!(sensitive(&kept), said("earlier on"));
    // An event showed it, and the document has no trace.
    let issues = all_issues();
    let seen = Seen {
        high: Issues::new(),
        sensitive: [("demo".to_owned(), 41)].into(),
        stay: Stay::Opened,
        after: 0,
    };
    let now: Read<'_> = Read {
        events: &[],
        issues: &issues,
        seen: &seen,
    };
    let labels = judge(&base, target(), "acme/demo", &now).unwrap();
    assert_eq!(labels.closing[0].sensitive, said("earlier on"));
    assert!(labels.issue.sensitive.is_none());
    // The memory left out a row of any label.
    let mut cut = base.clone();
    cut["seen"] = json!({"labels":[],"whole":false});
    let labels = plain(&cut).unwrap();
    assert_eq!(labels.closing[0].sensitive, said("possible earlier on"));
    // An unknown history is one cause, not two.
    let mut unread = base.clone();
    unread["read"]["complete"] = json!(false);
    unread["read"]["subjects"][2]["transitions"] = json!({"state":"unknown","reason":"cut"});
    let labels = plain(&unread).unwrap();
    assert!(labels.closing[0].high.is_some() && labels.closing[0].sensitive.is_none());
}

/// v2: only_the_owner_can_clear_risk_high_on_a_pr_or_issue.
#[test]
fn only_the_owner_can_clear_risk_high_on_a_pr_or_issue() {
    let base = example("asked-for-a-landing");
    let removed = |actor: Value| {
        json!([{"label":"RISK-high","action":"removed","id":9,
            "at":"2026-12-21T12:00:00Z","actor":actor}])
    };
    let by = |owner: bool| json!({"id":8,"login":"who","owner":owner});
    for number in [40, 12, 41] {
        for (latest, high) in [
            (removed(by(true)), false),
            (removed(by(false)), true),
            (removed(Value::Null), true),
            // An empty history clears nothing that was seen.
            (json!([]), true),
        ] {
            let mut doc = base.clone();
            for s in doc["read"]["subjects"].as_array_mut().unwrap() {
                s["labels"]["names"] = json!([]);
                s["transitions"]["latest"] = match s["number"] == number {
                    true => latest.clone(),
                    false => json!([]),
                };
            }
            let labels = judged(&doc, Stay::Opened, &[("demo", number)], &[]).unwrap();
            assert_eq!(any_high(&labels), high, "{number} {latest}");
        }
    }
    // Never seen, and no record of it: nothing to clear.
    let mut doc = base;
    for s in doc["read"]["subjects"].as_array_mut().unwrap() {
        s["labels"]["names"] = json!([]);
        s["transitions"]["latest"] = json!([]);
    }
    assert!(!any_high(&plain(&doc).unwrap()));
    // An unknown history leaves the floor up; unknown labels stop the ask.
    doc["read"]["complete"] = json!(false);
    doc["read"]["subjects"][2]["transitions"] = json!({"state":"unknown","reason":"cut"});
    assert!(any_high(&plain(&doc).unwrap()));
    doc["read"]["subjects"][2]["labels"] = json!({"state":"unknown","reason":"cut"});
    let why = plain(&doc).unwrap_err().to_string();
    assert_eq!(why, "labels of acme/demo#41 unknown");
}

/// The review's sequence on #3276: a partial read saw it, then no trace.
#[test]
fn an_empty_history_does_not_clear_a_remembered_label() {
    for name in [
        "risk-seen-history-not-read",
        "risk-seen-then-no-trace",
        "risk-seen-then-no-trace-restarted",
        "risk-seen-then-no-trace-after-a-restart",
        "seen-risk-gone-without-a-record",
    ] {
        let doc = example(name);
        if doc["state"] == "read" {
            assert!(any_high(&plain(&doc).unwrap()), "{name}");
        } else {
            assert!(plain(&doc).is_err(), "{name}");
        }
    }
    // A row that did not fit can be of any subject and label.
    let mut doc = example("closes-nothing");
    assert!(!any_high(&plain(&doc).unwrap()));
    doc["seen"] = json!({"labels":[],"whole":false});
    let labels = plain(&doc).unwrap();
    assert!(labels.pr.high.is_some() && labels.issue.high.is_some());
    // The owner's removal on record can be older than what did not fit, and
    // than a sighting that states no record. Other labels hold nothing back.
    let base = example("asked-for-a-landing");
    assert!(plain(&base).unwrap().closing[0].high.is_none());
    let row = |label: &str| json!({"full_repo":"acme/demo","number":41,"label":label});
    for (seen, high) in [
        (json!({"labels":[],"whole":false}), true),
        (json!({"labels":[row("Risk-High")],"whole":true}), true),
        (json!({"labels":[row("bug")],"whole":true}), false),
    ] {
        let mut doc = base.clone();
        doc["seen"] = seen;
        let labels = plain(&doc).unwrap();
        assert_eq!(labels.closing[0].high.is_some(), high, "{}", doc["seen"]);
    }
    // What did not fit has an order: a removal from there on is later. No
    // empty history clears anything then.
    let since = example("seen-label-did-not-fit-removed-by-the-owner-since");
    let from = |edit: &dyn Fn(&mut Value)| {
        let mut doc = since.clone();
        edit(&mut doc);
        let labels = plain(&doc).unwrap();
        assert!(labels.pr.high.is_some() && labels.issue.high.is_some());
        labels.closing[0].high.is_some()
    };
    assert!(!from(&|_| {}));
    assert!(!from(&|d| d["seen"]["from"] = json!(344)));
    assert!(from(&|d| d["seen"]["from"] = json!(345)));
    assert!(from(
        &|d| _ = d["seen"].as_object_mut().unwrap().remove("from")
    ));
    for name in [
        "linked-issue-high-by-a-webhook-after-a-restart",
        "seen-label-did-not-fit-after-a-restart",
    ] {
        assert!(
            plain(&example(name)).unwrap().closing[0].high.is_some(),
            "{name}"
        );
    }
}

/// hgl-ai#7264: why risk-high counts on each subject, and what ends it.
#[test]
fn a_risk_that_counts_names_its_subject_and_its_end() {
    let mut base = example("asked-for-a-landing");
    for s in base["read"]["subjects"].as_array_mut().unwrap() {
        s["labels"]["names"] = json!([]);
        s["transitions"]["latest"] = json!([]);
    }
    let said = |number: u64, seen: bool, edit: &dyn Fn(&mut Value, usize)| {
        let mut doc = base.clone();
        let subjects = doc["read"]["subjects"].as_array().unwrap();
        let at = subjects.iter().position(|s| s["number"] == number);
        edit(&mut doc, at.unwrap());
        let seen = seen.then_some(("demo", number));
        let labels = judged(&doc, Stay::Opened, seen.as_slice(), &[]).unwrap();
        assert_eq!(labels.task, "#12");
        match number {
            40 => labels.pr.high,
            12 => labels.issue.high,
            _ => labels.closing[0].high.clone(),
        }
    };
    let on = |doc: &mut Value, at: usize| {
        doc["read"]["subjects"][at]["labels"]["names"] = json!(["Risk-High"]);
    };
    let unread = |doc: &mut Value, at: usize| {
        doc["read"]["complete"] = json!(false);
        let unknown = json!({"state":"unknown","reason":"cut"});
        doc["read"]["subjects"][at]["transitions"] = unknown;
    };
    let lost = |doc: &mut Value, _: usize| doc["seen"] = json!({"labels":[],"whole":false});
    for (number, name) in [(40, "PR #40"), (12, "task #12"), (41, "closing issue #41")] {
        let is = |seen, edit: &dyn Fn(&mut Value, usize), why: String| {
            assert_eq!(said(number, seen, edit), Some(why));
        };
        assert_eq!(said(number, false, &|_, _| {}), None);
        let why = format!("risk-high on {name}, until the owner removes it");
        is(false, &on, why);
        let earlier = format!("risk-high seen or possible earlier on {name}");
        let why = format!("{earlier}, until the owner adds it and removes it again");
        is(true, &|_, _| {}, why);
        is(false, &lost, format!("{earlier}, which no removal clears"));
        let unknown = format!("unknown label history of {name}");
        let read = "the forge reads the history whole";
        let why =
            format!("{unknown}, until {read} with no risk-high that the owner did not remove");
        is(false, &unread, why);
        let recorded = "a removal of risk-high by the owner is on record";
        is(
            true,
            &unread,
            format!("{unknown}, until {recorded} and {read}"),
        );
        // The conditions add up.
        let remembers = |doc: &mut Value, _: usize| {
            let row = json!({"full_repo":"acme/demo","number":number,"label":"risk-high"});
            doc["seen"] = json!({"labels":[row],"whole":true});
        };
        let cut = |doc: &mut Value, _: usize| {
            doc["seen"] = json!({"labels":[],"whole":false,"from":345});
        };
        let both = |doc: &mut Value, at: usize| {
            remembers(doc, at);
            doc["seen"]["whole"] = json!(false);
            doc["seen"]["from"] = json!(345);
        };
        let owner = "the owner removes it";
        let again = "the owner adds it and removes it again";
        let later = "(record 345 or later)";
        let accounts = "a read accounts for the risk-high that it remembers";
        let present = format!("risk-high on {name}");
        type Edit<'a> = &'a dyn Fn(&mut Value, usize);
        let cases: [(bool, bool, Edit, String); 9] = [
            (
                true,
                false,
                &cut,
                format!("{present}, until {owner} {later}"),
            ),
            (
                true,
                true,
                &|_, _| {},
                format!("{present}, until {owner} and {read}"),
            ),
            (
                true,
                true,
                &cut,
                format!("{present}, until {owner} {later} and {read}"),
            ),
            (
                true,
                true,
                &remembers,
                format!("{present}, until {owner} and {read} and {accounts}"),
            ),
            (
                true,
                true,
                &both,
                format!("{present}, until {owner} {later} and {read} and {accounts}"),
            ),
            (
                true,
                true,
                &lost,
                format!("{present}, which no removal clears"),
            ),
            (
                false,
                false,
                &cut,
                format!("{earlier}, until {again} {later}"),
            ),
            (
                false,
                false,
                &remembers,
                format!("{earlier}, until {again} and {accounts}"),
            ),
            (
                false,
                true,
                &both,
                format!("{unknown}, until {recorded} {later} and {read} and {accounts}"),
            ),
        ];
        for (there, unknown, memory, why) in cases {
            let edit = |doc: &mut Value, at: usize| {
                if there {
                    on(doc, at);
                }
                if unknown {
                    unread(doc, at);
                }
                memory(doc, at);
            };
            is(false, &edit, why);
        }
    }
}

#[test]
fn a_document_that_fails_a_readers_check_gives_no_credit() {
    let base = example("asked-for-a-landing");
    assert!(plain(&base).is_ok());
    type Edit = fn(&mut Value);
    let cases: [(&str, Edit); 15] = [
        ("invalid risk evidence", |d| d["repo"] = json!("other")),
        ("invalid risk evidence", |d| d["pr"] = json!(41)),
        ("invalid risk evidence", |d| {
            d["read"]["complete"] = json!("yes")
        }),
        ("risk evidence of another repository", |d| {
            d["read"]["full_repo"] = json!("team/demo")
        }),
        ("risk evidence of another stay at the head", |d| {
            d["read"]["head"] = json!("b".repeat(40))
        }),
        ("risk evidence of another stay at the head", |d| {
            d["read"]["visit"] = json!({"by":"push","push":70})
        }),
        ("a label seen on acme/demo#41 is not accounted for", |d| {
            let row = json!({"full_repo":"acme/demo","number":41,"label":"bug","from":1});
            d["seen"] = json!({"labels":[row],"whole":true});
        }),
        ("risk evidence without the task", |d| {
            d["read"]["task"]["named"]["number"] = json!(13)
        }),
        ("risk evidence without the task", |d| {
            d["read"]["task"]["named"]["full_repo"] = json!("team/demo")
        }),
        ("risk subjects are not those named", |d| {
            d["read"]["subjects"].as_array_mut().unwrap().pop();
        }),
        ("risk subjects are not those named", |d| {
            d["read"]["closing"]["references"]
                .as_array_mut()
                .unwrap()
                .pop();
        }),
        ("a risk subject is there twice", |d| {
            let list = d["read"]["subjects"].as_array_mut().unwrap();
            list.push(list[0].clone());
        }),
        ("labels and history of acme/demo#41 disagree", |d| {
            d["read"]["subjects"][2]["labels"]["names"] = json!(["risk-high"])
        }),
        ("labels and history of acme/demo#12 disagree", |d| {
            let latest = &mut d["read"]["subjects"][1]["transitions"]["latest"];
            let row = latest[0].clone();
            latest.as_array_mut().unwrap().push(row);
        }),
        (
            "the history of acme/demo#12 has a record after its last",
            |d| {
                let history = &mut d["read"]["subjects"][1]["transitions"];
                history["last"] = json!(history["latest"][0]["id"].as_u64().unwrap() - 1);
            },
        ),
    ];
    for (why, edit) in cases {
        let mut doc = base.clone();
        edit(&mut doc);
        assert_eq!(plain(&doc).unwrap_err().to_string(), why);
    }
    let seen = Seen {
        high: Issues::new(),
        sensitive: Issues::new(),
        stay: Stay::Opened,
        after: 0,
    };
    let unread: Read<'_> = Read {
        events: &[],
        issues: &Issues::new(),
        seen: &seen,
    };
    let e = judge(&base, target(), "acme/demo", &unread).unwrap_err();
    assert_eq!(
        e.to_string(),
        "events of a closing issue are still to be read"
    );
}

/// Review 12712 of #3281: demo#17 is tools#5 now.
#[test]
fn a_moved_issue_keeps_what_was_seen_under_its_first_name() {
    let closing = example("closing-issue-was-moved");
    let mut task = example("closes-nothing");
    task["read"]["task"]["to"] = json!({"full_repo":"acme/tools","number":5});
    for s in task["read"]["subjects"].as_array_mut().unwrap() {
        if s["number"] == 12 {
            (s["full_repo"], s["number"]) = (json!("acme/tools"), json!(5));
        }
        s["labels"]["names"] = json!([]);
        s["transitions"]["latest"] = json!([]);
    }
    let owner = json!([{"label":"risk-high","action":"removed","id":9,
        "at":"2026-12-22T09:00:00Z","actor":{"id":8,"login":"who","owner":true}}]);
    for (doc, first) in [(closing, ("demo", 17)), (task, ("demo", 12))] {
        assert!(!any_high(&plain(&doc).unwrap()));
        let mut cleared = doc.clone();
        let subjects = cleared["read"]["subjects"].as_array_mut().unwrap();
        let moved = subjects.iter_mut().find(|s| s["number"] == 5).unwrap();
        moved["transitions"]["latest"] = owner.clone();
        for name in [first, ("tools", 5)] {
            let labels = judged(&doc, Stay::Opened, &[name], &[]).unwrap();
            assert!(any_high(&labels), "{name:?}");
            assert!(labels.subjects.contains(&(name.0.into(), name.1)));
            assert!(named(&doc).contains(&(name.0.into(), name.1)));
            let labels = judged(&cleared, Stay::Opened, &[name], &[]).unwrap();
            assert!(!any_high(&labels), "{name:?}");
        }
        // The memory of the document under the first name counts as well.
        let mut kept = doc.clone();
        let row = json!({"full_repo":"acme/demo","number":first.1,"label":"Risk-High"});
        kept["seen"] = json!({"labels":[row],"whole":true});
        assert!(any_high(&plain(&kept).unwrap()));
    }
}

#[test]
fn a_moved_issue_needs_the_events_under_both_names() {
    let doc = example("closing-issue-was-moved");
    let seen = Seen {
        high: Issues::new(),
        sensitive: Issues::new(),
        stay: Stay::Opened,
        after: 0,
    };
    let both = [("demo".to_owned(), 17), ("tools".to_owned(), 5)];
    for one in &both {
        let now: Read<'_> = Read {
            events: &[],
            issues: &[one.clone()].into(),
            seen: &seen,
        };
        let why = judge(&doc, target(), "acme/demo", &now).unwrap_err();
        assert!(why.to_string().contains("still to be read"), "{why}");
    }
    let mut late = event(
        include_bytes!("../../../../contracts/forge/evt.forge.issue.v1.examples/ok/labelled.json"),
        413,
    );
    late.env.about.as_mut().unwrap().issue = None;
    late.body["number"] = json!(17);
    let why = judged(&doc, Stay::Opened, &[], &[late]).unwrap_err();
    assert_eq!(why.to_string(), "risk evidence is older than EVT 413");
}

/// The labels of the pull request are not those of a task, whatever the
/// document or the ask says.
#[test]
fn the_pull_request_is_never_its_own_task() {
    let mut doc = example("closes-nothing");
    doc["read"]["task"]["to"]["number"] = json!(40);
    let subjects = doc["read"]["subjects"].as_array_mut().unwrap();
    subjects.retain(|s| s["number"] == 40);
    subjects[0]["labels"]["names"] = json!(["tier-2", "complexity:simple", "risk:low"]);
    subjects[0]["transitions"]["latest"] = json!([]);
    let why = plain(&doc).unwrap_err().to_string();
    assert_eq!(why, "the task is the pull request itself");
    doc["read"]["task"] = Value::Null;
    doc["read"]["complete"] = json!(false);
    let now = opened_read();
    let t = Target {
        issue: 40,
        ..target()
    };
    let why = judge(&doc, t, "acme/demo", &now).unwrap_err().to_string();
    assert_eq!(why, "risk evidence without the task");
}

fn event(bytes: &[u8], seq: u64) -> Message {
    let mut m = Message::decode(bytes, Place::new("EVT", seq)).unwrap();
    let about = m.env.about.as_mut().unwrap();
    about.repo = Some("demo".into());
    m
}

#[test]
fn a_change_after_the_read_makes_it_old_but_a_read_at_the_head_does_not() {
    let doc = example("asked-for-a-landing");
    let through = doc["read"]["refresh"]["through"].as_u64().unwrap();
    let mut pr = event(
        include_bytes!("../../../../contracts/forge/evt.forge.pr.v1.examples/ok/read.json"),
        through + 1,
    );
    let about = pr.env.about.as_mut().unwrap();
    about.pr = Some(40);
    about.head = Some(HEAD.into());
    let mut issue = event(
        include_bytes!("../../../../contracts/forge/evt.forge.issue.v1.examples/ok/labelled.json"),
        through + 1,
    );
    issue.env.about.as_mut().unwrap().issue = None;
    let old = |m: &Message| {
        let judged = judged(&doc, Stay::Opened, &[], std::slice::from_ref(m));
        judged.err().map(|e| e.to_string())
    };
    let why = Some(format!("risk evidence is older than EVT {}", through + 1));
    assert_eq!(old(&pr), None);
    pr.env.about.as_mut().unwrap().head = Some("b".repeat(40));
    assert_eq!(old(&pr), why);
    pr.env.about.as_mut().unwrap().head = Some(HEAD.into());
    pr.body["kind"] = json!("pull-request-edited");
    assert_eq!(old(&pr), why);
    pr.place.seq = through;
    assert_eq!(old(&pr), None);
    pr.place.seq = through + 1;
    pr.env.about.as_mut().unwrap().pr = Some(41);
    assert_eq!(old(&pr), None);
    for (number, changed) in [(12, true), (41, true), (99, false)] {
        issue.body["number"] = json!(number);
        assert_eq!(old(&issue).is_some(), changed, "{number}");
    }
    issue.body["number"] = json!(41);
    issue.env.sender = "tester".into();
    assert_eq!(old(&issue), None);
    // A comment or a review, at any head: its text can name a closing issue.
    for bytes in [
        &include_bytes!(
            "../../../../contracts/forge/evt.forge.comment.v1.examples/ok/created.json"
        )[..],
        include_bytes!("../../../../contracts/forge/evt.forge.review.v1.examples/ok/changes.json"),
    ] {
        let mut m = event(bytes, through + 1);
        for (pr, number, changed) in [
            (Some(40), 40, true),
            (None, 40, true),
            (Some(41), 41, false),
            (None, 41, false),
        ] {
            m.env.about.as_mut().unwrap().pr = pr;
            m.body["number"] = json!(number);
            assert_eq!(old(&m), why.clone().filter(|_| changed), "{pr:?} {number}");
        }
        m.body["number"] = json!(40);
        m.env.about.as_mut().unwrap().repo = Some("other".into());
        assert_eq!(old(&m), None);
        m.env.about.as_mut().unwrap().repo = Some("demo".into());
        m.place.seq = through;
        assert_eq!(old(&m), None);
    }
}

fn reply(id: &str, sender: &str, reply: Reply) -> Message {
    let bytes = json!({"env":{"id":"answer","kind":"reply.forge.refresh-risk","v":1,
        "time":"20261222T081600Z","sender":sender},"body":reply.body(id)});
    Message::decode(&serde_json::to_vec(&bytes).unwrap(), Place::new("INBOX", 0)).unwrap()
}

#[test]
fn only_the_answer_to_this_request_is_a_proof() {
    let value = json!({"revision":90,"refresh":"rf-0020"});
    let good = Reply::value(value.clone());
    let found = proof(&reply("ask-1", "forge", good.clone()), "ask-1".into()).unwrap();
    assert_eq!(found.revision, Revision(90));
    assert_eq!(found.refresh, "rf-0020");
    for (id, sender, answer) in [
        ("ask-2", "forge", good.clone()),
        ("ask-1", "builder", good.clone()),
        ("ask-1", "forge", good.repeated()),
        ("ask-1", "forge", Reply::accepted()),
        ("ask-1", "forge", Reply::done()),
        ("ask-1", "forge", Reply::refused("too large")),
        (
            "ask-1",
            "forge",
            Reply::value(json!({"risk":value.clone()})),
        ),
        ("ask-1", "forge", Reply::value(json!({"revision":90}))),
        ("ask-1", "forge", Reply::value(json!({"refresh":"rf-0020"}))),
    ] {
        assert!(proof(&reply(id, sender, answer), "ask-1".into()).is_err());
    }
}

/// A clock whose waits never end, so that the reply always comes first.
struct Patient(ScriptedClock);

#[async_trait::async_trait]
impl Clock for Patient {
    fn now(&self) -> Time {
        self.0.now()
    }

    async fn until(&self, _: Time) {
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_reply_at_the_end_of_the_wait_is_too_late() -> Result<()> {
    for (left, taken) in [(1, true), (0, false)] {
        let clock = ScriptedClock::at_epoch();
        let hub = MemoryHub::new(Arc::new(Patient(clock.clone())));
        let rights = include_str!("../../../../contracts/forge/hub.toml");
        hub.rights(&toml::from_str(rights)?);
        let forge = hub.connect("forge");
        let lander = hub.connect("lander");
        let wait = chrono::Duration::seconds(30);
        let until = clock.now() + wait;
        let answer = async {
            let mut requests = forge.requests("forge").await?;
            let delivery = requests.next().await.unwrap()?;
            let m = delivery.message.clone().unwrap();
            clock.advance(wait - chrono::Duration::seconds(left));
            let value = json!({"revision":90,"refresh":"rf-0020"});
            forge
                .answer(&m, Reply::value(value).body(&m.env.id))
                .await?;
            std::future::pending::<Result<_>>().await
        };
        let asked = tokio::select! {
            asked = ask(&lander, target(), Stay::Opened, until) => asked,
            never = answer => never?,
        };
        let why = asked.err().map(|e| e.to_string());
        let late = "the risk refresh came too late".to_owned();
        assert_eq!(why, (!taken).then_some(late));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_document_of_another_refresh_or_revision_is_no_proof() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let forge = hub.connect("forge");
    let lander = hub.connect("lander");
    let doc = example("asked-for-a-landing");
    let name = "doc.forge.risk.demo.40";
    let read = opened_read();
    let find =
        async |proof: Option<&Proof>| labels(&lander, target(), "acme/demo", &read, proof).await;
    assert!(find(None).await.is_err());
    let revision = forge.doc_create(name, doc.clone()).await?;
    let proof = |request: &str, refresh: &str, revision| Proof {
        request: request.into(),
        refresh: refresh.into(),
        revision,
    };
    let good = proof("ask-land-40-1", "rf-0020", revision);
    let (at, _) = find(Some(&good)).await?;
    at.verify(&lander).await?;
    for bad in [
        proof("ask-land-40-2", "rf-0020", revision),
        proof("ask-land-40-1", "rf-0021", revision),
        proof("ask-land-40-1", "rf-0020", Revision(revision.0 + 1)),
    ] {
        assert!(find(Some(&bad)).await.is_err());
    }
    // The same value under a later revision is not the one judged.
    forge.doc_update(name, doc, revision).await?;
    assert!(find(Some(&good)).await.is_err());
    assert!(at.verify(&lander).await.is_err());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn only_matching_requested_gaps_hold_a_train_member() -> Result<()> {
    const UNKNOWN: &str = "a label was seen here, and the history does not account for it";
    const UNACCOUNTED: &str = "the history does not account for a label that was seen here, \
        the first of this subject in seen.labels of doc.forge.risk. \
        The owner has to add and remove that label again on the forge";
    // `named` and `first` have the reason that means the first label. By any
    // other reason the order of the labels says nothing.
    for outcome in [
        "same",
        "order",
        "named",
        "first",
        "changed",
        "label",
        "recovered",
        "refused",
    ] {
        let clock = ScriptedClock::at_epoch();
        let hub = MemoryHub::new(Arc::new(Patient(clock.clone())));
        hub.rights(&toml::from_str(include_str!(
            "../../../../contracts/forge/hub.toml"
        ))?);
        let forge = hub.connect("forge");
        let lander = hub.connect("lander");
        let read = opened_read();
        let answer = async {
            let mut requests = forge.requests("forge").await?;
            let mut revision = None;
            for n in 1..=2 {
                let delivery = requests.next().await.unwrap()?;
                let m = delivery.message.clone().unwrap();
                delivery.ack().await?;
                clock.advance(chrono::Duration::seconds(35));
                if n == 2 && outcome == "refused" {
                    forge
                        .answer(&m, Reply::refused("unavailable").body(&m.env.id))
                        .await?;
                    break;
                }
                let mut doc = example("asked-for-a-landing");
                if n == 1 || outcome != "recovered" {
                    doc["read"]["complete"] = json!(false);
                    let reason = if n == 2 && outcome == "changed" {
                        "cut"
                    } else if matches!(outcome, "named" | "first") {
                        UNACCOUNTED
                    } else {
                        UNKNOWN
                    };
                    doc["read"]["subjects"][0]["transitions"] =
                        json!({"state":"unknown","reason":reason});
                    let [a, b] = match (n, outcome) {
                        (2, "label") => ["tier-3", "other"],
                        (2, "order" | "first") => ["other", "tier-2"],
                        _ => ["tier-2", "other"],
                    };
                    // The first row of all is of another subject.
                    doc["seen"] = json!({"whole":true,"labels":[
                        {"full_repo":"acme/demo","number":41,"label":"bug"},
                        {"full_repo":"acme/demo","number":40,"label":a},
                        {"full_repo":"acme/demo","number":40,"label":b}
                    ]});
                }
                let id = format!("rf-002{n}");
                doc["read"]["refresh"]["id"] = json!(id);
                doc["read"]["refresh"]["asks"] = json!([m.env.id]);
                let name = "doc.forge.risk.demo.40";
                let rev = match revision {
                    None => forge.doc_create(name, doc).await?,
                    Some(old) => forge.doc_update(name, doc, old).await?,
                };
                revision = Some(rev);
                let reply = Reply::value(json!({"revision":rev.0,"refresh":id}));
                forge.answer(&m, reply.body(&m.env.id)).await?;
            }
            std::future::pending::<Result<_>>().await
        };
        let lease = clock.now() + chrono::Duration::seconds(120);
        let proof = train_proof(
            &lander,
            target(),
            "acme/demo",
            &read,
            lease,
            chrono::Duration::seconds(60),
        );
        let result = tokio::select! { found = proof => found, never = answer => never? };
        if outcome == "recovered" {
            assert_eq!(result?.refresh, "rf-0022");
        } else {
            let error = result.err().context("incomplete proof accepted")?;
            let held = match outcome {
                "same" | "order" => Some(("other, tier-2", UNKNOWN)),
                "named" => Some(("tier-2", UNACCOUNTED)),
                _ => None,
            };
            assert_eq!(error.is::<Persistent>(), held.is_some(), "{error:#}");
            if let Some((names, reason)) = held {
                let whole = format!(
                    "PR #40 needs a complete risk read. acme/demo#40 ({names}) \
                     after two refreshes: {reason}"
                );
                assert_eq!(error.to_string(), whole, "{outcome}");
            } else if matches!(outcome, "changed" | "label" | "first") {
                assert!(error.to_string().contains("still changing"));
            } else {
                assert!(error.to_string().contains("unavailable"));
            }
        }
    }
    Ok(())
}
