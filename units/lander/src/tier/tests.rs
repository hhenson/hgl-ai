use super::*;
use hgl_ai_kit::Place;
use serde_json::json;

fn paths<const N: usize>(items: [&str; N]) -> BTreeSet<String> {
    items.into_iter().map(String::from).collect()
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
    for settings in [settings, example!("ok/forge-landing")] {
        let gate = Gate::read(&settings, "hgl-ai").unwrap();
        let task = ["risk:ordinary".into(), "bug".into(), "tier-1".into()];
        for files in [
            paths([]),
            paths(["README.md"]),
            paths(["docs/a.md", "x/tests/a", "src/parser_tests.rs"]),
            paths(["src/lib.rs"]),
            paths(["docs/roles.md", "src/lib.rs"]),
            paths(["tests/Cargo.toml"]),
        ] {
            let check = |pr: &[String]| gate.assess(&files, &task, pr);
            assert!(
                check(&[])
                    .unwrap_err()
                    .to_string()
                    .contains("missing PR tier")
            );
            assert!(
                check(&["tier-1".into()])
                    .unwrap_err()
                    .to_string()
                    .contains("minimum 2")
            );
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
            gate.assess(&files, &task, &pr)
                .unwrap_err()
                .to_string()
                .contains("minimum 3")
        );
        pr.push("tier-3".into());
        assert_eq!(
            gate.assess(&files, &task, &pr).unwrap(),
            Assessment {
                tier: 3,
                review_receipt: true,
                bar: None
            }
        );
    }
    assert_eq!(
        gate.assess(&paths(["Sensitive/x"]), &ordinary, &two)
            .unwrap(),
        Assessment {
            tier: 2,
            review_receipt: false,
            bar: None
        }
    );
    assert_eq!(
        gate.assess(&paths(["design/x"]), &ordinary, &two).unwrap(),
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
        owner.assess(&paths([]), &ordinary, &two).unwrap(),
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
        assert!(owner.assess(&paths([]), &task, &two).is_err());
    }
}

#[test]
fn only_complete_current_forge_facts_count() {
    let decode = |bytes: &[u8], seq| Message::decode(bytes, Place::new("EVT", seq)).unwrap();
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
    let target = Target {
        repo: "hgl-ai",
        issue: 2385,
        pr: 2410,
        head: "1f0d3c4b5a69788796a5b4c3d2e1f00112233445",
        main: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    };
    let events = [issue, pr, opened];
    let check = |events: &[Message]| facts::labels(target, events);
    assert_eq!(check(&events).unwrap().pr, ["tier-2"]);
    for i in 0..3 {
        let mut absent = events.to_vec();
        absent.remove(i);
        assert!(check(&absent).is_err());
    }
    let mut later = events[2].clone();
    later.env.id = "later".into();
    later.place.seq = 4;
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
    let mut bad = events.clone();
    bad[0].env.sender = "tester".into();
    assert!(check(&bad).is_err());
    let mut removed = events.to_vec();
    removed.push(decode(
        include_bytes!("../../../../contracts/forge/evt.forge.pr.v1.examples/ok/unlabelled.json"),
        5,
    ));
    assert!(check(&removed).unwrap().pr.is_empty());
}
