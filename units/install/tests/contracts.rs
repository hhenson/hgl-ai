#[path = "../src/reader.rs"]
mod reader;
use hgl_ai_kit::testing::player::{Contracts, UnitToml};
use std::path::{Path, PathBuf};

#[test]
fn landed_reader_checks_referenced_seat() {
    let event: serde_json::Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/evt.lander.landed.v1.examples/ok/review-two-stages.json"
    ))
    .unwrap();
    let id = "evt.lander.landed.v1";
    let mut body = event["body"].clone();
    assert!(reader::accepts(id, &body));

    body["review"]["stages"][0]["seat"]["future_field"] = serde_json::json!(true);
    assert!(reader::accepts(id, &body));

    // The kit checks integer values by magnitude, including decimal JSON numbers.
    body["review"]["stages"][0]["seat"]["issue"] = serde_json::json!(12.0);
    assert!(reader::accepts(id, &body));

    body["review"]["stages"][0]["seat"]["issue"] = serde_json::json!(0);
    assert!(!reader::accepts(id, &body));
}

#[test]
fn embedded_reader_checks_landed_unit_fragment() {
    let mut attempt: serde_json::Value = serde_json::from_str(include_str!(
        "../../../contracts/lander/landing-attempt.v4.examples/ok/one-member.json"
    ))
    .unwrap();
    let id = "landing-attempt.v4";
    assert!(reader::accepts(id, &attempt));

    // The gate row's unit constraint points into evt.lander.landed.v1.
    attempt["land"]["gate"][0]["unit"] = serde_json::json!("Invalid unit");
    assert!(!reader::accepts(id, &attempt));
}

#[test]
fn installed_contracts() {
    let unit = UnitToml::load(Path::new("unit.toml")).unwrap();
    assert_eq!(unit.commands, ["install", "doctor"]);
    let mut contracts = Contracts::open(&[PathBuf::from("../../contracts")]).unwrap();
    let value = toml::from_str(include_str!("../unit.toml")).unwrap();
    assert!(contracts.check("file.unit.v1", &value).is_empty());
    for id in unit.consumes.iter().chain(&unit.provides) {
        let (good, bad) = contracts.examples(id).unwrap();
        assert!(!good.is_empty() && !bad.is_empty(), "{id}");
        let embedded = matches!(
            id.as_str(),
            "file.unit.v1"
                | "file.release.release.v1"
                | "cmd.cli.help.v1"
                | "cmd.seat.describe.v1"
                | "cmd.seat.usage.v1"
                | "cmd.seat.login.v1"
                | "file.lander.landing.v1"
                | "doc.lander.queue.v1"
                | "landing-attempt.v1"
                | "landing-attempt.v2"
                | "landing-attempt.v4"
                | "landing-attempt.v5"
                | "landing-attempt.v6"
                | "landing-attempt.v7"
                | "landing-attempt.v8"
                | "landing-attempt.v9"
                | "evt.lander.landed.v1"
                | "receiver-answer.v1"
                | "health.v1"
        );
        // The reader takes the body of a message, whose example is the whole of it.
        let own = |value: &serde_json::Value| match id.starts_with("evt.") {
            true => value["body"].clone(),
            false => value.clone(),
        };
        for example in good {
            assert!(
                contracts.check(id, &example.value).is_empty(),
                "{:?}",
                example.file
            );
            let future = contracts.with_unknown(id, &example.value);
            if embedded {
                assert!(
                    reader::accepts(id, &own(&example.value)),
                    "{:?}",
                    example.file
                );
                assert!(reader::accepts(id, &own(&future)), "{:?}", example.file);
                if matches!(
                    id.as_str(),
                    "cmd.cli.help.v1" | "cmd.seat.describe.v1" | "cmd.seat.usage.v1"
                ) && example.value["exit"] == 0
                {
                    assert!(reader::success(id, &example.value["result"]));
                }
            }
            assert!(
                contracts.check(id, &future).is_empty(),
                "{:?}",
                example.file
            );
        }
        for example in bad {
            if embedded {
                assert!(
                    !reader::accepts(id, &own(&example.value)),
                    "{:?}",
                    example.file
                );
            }
            assert!(
                !contracts.check(id, &example.value).is_empty(),
                "{:?}",
                example.file
            );
        }
    }
}
