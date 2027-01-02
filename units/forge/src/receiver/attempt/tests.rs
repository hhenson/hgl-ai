use super::*;
use crate::receiver::Mark;
use hgl_ai_kit::testing::schema::Schemas;
use serde_json::json;

const FILES: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/examples.rs"));

/// The examples of the contract `id` that are `kind`, by file name.
fn examples(id: &str, kind: &str) -> Vec<(&'static str, Value)> {
    let dir = format!("{id}.examples/{kind}/");
    let found: Vec<_> = FILES
        .iter()
        .filter_map(|(path, data)| {
            let (_, name) = path.split_once(&dir)?;
            Some((name, serde_json::from_slice(data).unwrap()))
        })
        .collect();
    assert!(!found.is_empty(), "no {kind} examples of {id}");
    found
}

/// What the receiver writes, against the contract's schema.
fn assert_stated(id: &str, value: &Value) {
    let dir = tempfile::tempdir().unwrap();
    let name = format!("{id}.schema.json");
    let (_, schema) = FILES
        .iter()
        .find(|(path, _)| path.ends_with(&name))
        .unwrap();
    let file = dir.path().join(name);
    std::fs::write(&file, schema).unwrap();
    let wrong = Schemas::new(&[dir.path().into()]).validate(&file, value);
    assert!(wrong.is_empty(), "{value}: {wrong:?}");
}

/// The attempt in a mark with this body, and the nonce that a refusal states.
fn read(body: &Value) -> (Result<Attempt>, Option<String>) {
    let mut nonce = None;
    let message = format!("lander mark\n\n{body}\n");
    let attempt = Attempt::read(&message, |n| nonce = Some(n.to_owned()));
    (attempt, nonce)
}

#[test]
fn an_attempt_is_read_as_the_contract_has_it() {
    for (name, body) in examples("landing-attempt.v1", "ok") {
        let attempt = read(&body).0.unwrap_or_else(|e| panic!("{name}: {e:#}"));
        assert_eq!(attempt.nonce, body["nonce"], "{name}");
        assert_stated("landing-attempt.v1", &json!(attempt));
        let message = attempt.message().unwrap();
        assert_eq!(Attempt::read(&message, |_| {}).unwrap(), attempt, "{name}");
        let evidence = attempt.land.as_ref().map(|l| (l.by, l.evidence.as_ref()));
        match (name, evidence) {
            ("mark-alone.json", None) | ("override.json", Some((By::Override, None))) => {}
            (_, Some((By::Rules, Some(e)))) => {
                let places = body["land"]["evidence"]["hub"].as_array().unwrap();
                for (bound, place) in e.hub.iter().zip(places) {
                    let made: chrono::DateTime<chrono::Utc> =
                        serde_json::from_value(place["created"].clone()).unwrap();
                    assert_eq!(
                        (&bound.created, bound.after),
                        (&made, place["after"].as_u64().unwrap())
                    );
                }
                assert_eq!(e.hub.len(), places.len());
                assert_eq!(e.issues.is_empty(), name == "no-issues.json");
            }
            other => panic!("{other:?}"),
        }
    }
    for (name, body) in examples("landing-attempt.v1", "bad") {
        let (attempt, nonce) = read(&body);
        assert!(attempt.is_err(), "{name}");
        // The lander finds its attempt by it, whatever else is wrong.
        assert_eq!(nonce.as_deref(), body["nonce"].as_str(), "{name}");
    }
}

#[test]
fn the_hook_dispatches_known_versions_and_names_even_a_refused_train() {
    for id in [
        "landing-attempt.v1",
        "landing-attempt.v2",
        "landing-attempt.v4",
    ] {
        for kind in ["ok", "bad"] {
            for (name, body) in examples(id, kind) {
                let mut nonce = None;
                let mark = Mark::read(&format!("lander mark\n\n{body}\n"), |n, _| {
                    nonce = Some(n.to_owned())
                });
                assert_eq!(nonce.as_deref(), body["nonce"].as_str(), "{id}/{name}");
                assert_eq!(mark.is_ok(), kind == "ok", "{id}/{name}: {:?}", mark.err());
            }
        }
    }
}

#[test]
fn a_unit_train_carries_one_bounded_pair_of_places_per_target() {
    use crate::receiver::{Update, train::Landing};
    let read = |body: &Value| Mark::read(&format!("lander mark\n\n{body}\n"), |_, _| {});
    let (_, good) = examples("landing-attempt.v4", "ok")
        .into_iter()
        .find(|(name, _)| *name == "units.json")
        .unwrap();
    let land = read(&good).unwrap().land.unwrap();
    let stated = &good["land"];
    assert_eq!(
        land.inputs().iter().map(|m| m.pr).collect::<Vec<_>>(),
        [12, 14]
    );
    assert_eq!(json!(land.evidence().unwrap().1), stated["evidence"]["hub"]);
    let Landing::Units(_, gate) = &land else {
        panic!()
    };
    assert_eq!(json!(gate), stated["gate"]);
    let main = Update {
        name: "refs/heads/main".into(),
        old: stated["base"].as_str().unwrap().into(),
        new: stated["tip"].as_str().unwrap().into(),
    };
    assert!(
        land.verify(
            &main,
            std::path::Path::new("demo.git"),
            &crate::receiver::tests::config(
                "judge_repository='Demo'\nunit_train_repositories=['demo']"
            )
            .unwrap()
        )
        .unwrap_err()
        .to_string()
        .contains("local landing settings")
    );
    for (path, bad) in [
        ("/land/gate/1/platform", json!("linux-x86_64")),
        ("/land/gate/1/build", json!(4001)),
        ("/land/gate/1/build", json!(4002)),
        ("/land/gate/1/verdict", json!(4003)),
        ("/land/gate/1/verdict", json!(4000)),
        ("/land/evidence/hub/8/after", json!(4004)),
        ("/land/evidence/hub/10/after", json!(4005)),
        ("/land/evidence/hub/8/subject", json!("evt.builder.not_run")),
        (
            "/land/evidence/hub/10/created",
            json!("2026-12-21T04:15:30Z"),
        ),
        ("/land/members/0/pr", json!(14)),
    ] {
        let mut body = good.clone();
        *body.pointer_mut(path).unwrap() = bad;
        assert!(read(&body).is_err(), "{path}");
    }
    let mut older = good;
    older["v"] = json!(2);
    older["land"]["gate"] = json!("unknown");
    assert!(matches!(
        read(&older).unwrap().land,
        Some(Landing::Train(_))
    ));
}

#[test]
fn a_train_requires_distinct_members_their_tip_and_receipt_coverage() {
    let (_, good) = examples("landing-attempt.v2", "ok").pop().unwrap();
    let read = |body: &Value| Mark::read(&format!("lander mark\n\n{body}\n"), |_, _| {});
    let land = read(&good).unwrap().land.unwrap();
    let inputs = land.inputs();
    assert_eq!(inputs.len(), 2);
    for (i, input) in inputs.iter().enumerate() {
        let m = &good["land"]["members"][i];
        assert_eq!(m["pr"], input.pr);
        assert_eq!(m["head"], input.head);
        assert_eq!(m["visit"], input.visit);
        assert_eq!(m["facts"], input.facts.unwrap());
        assert_eq!(m["issues"], json!(input.issues));
    }
    let last = &good["land"]["members"][1];
    for (path, bad) in [
        ("/land/members", json!([last])),
        ("/land/members/0/pr", last["pr"].clone()),
        ("/land/tip", good["land"]["base"].clone()),
        ("/land/evidence/hub/1/subject", json!("evt.roles.ready")),
        ("/land/evidence/hub/0/subject", json!("evt.>")),
        ("/land/evidence/hub/0/subject", json!("*.receiver.*")),
        ("/land/evidence/hub/12/stream", json!("KV_doc_receiver")),
        ("/land/evidence/hub/12/subject", json!("$KV.doc_receiver.>")),
        (
            "/land/evidence/hub/12/subject",
            json!("$KV.doc_rules.>.later"),
        ),
    ] {
        let mut body = good.clone();
        *body.pointer_mut(path).unwrap() = bad;
        assert!(read(&body).is_err(), "{path}");
    }
}

/// A newer lander adds a field: that is no reason to refuse. What must be
/// enforced has another version.
#[test]
fn an_unknown_field_is_ignored_and_an_unknown_version_is_not() {
    let (_, body) = examples("landing-attempt.v1", "ok")
        .into_iter()
        .find(|(name, _)| *name == "rules.json")
        .unwrap();
    let plain = read(&body).0.unwrap();
    for at in ["", "/land", "/land/evidence", "/land/evidence/hub/0"] {
        let mut more = body.clone();
        more.pointer_mut(at).unwrap()["later"] = json!({"a": 1});
        assert_eq!(read(&more).0.unwrap(), plain, "{at}");
    }
    let mut next = body.clone();
    next["v"] = json!(3);
    next["land"] = json!("another shape");
    let (attempt, nonce) = read(&next);
    let why = attempt.unwrap_err().to_string();
    assert!(why.contains("does not know the version"), "{why}");
    assert_eq!(nonce.as_deref(), body["nonce"].as_str());
    // One that no refusal could state.
    for bad in [json!(""), json!("n".repeat(129)), json!(7)] {
        next["nonce"] = bad;
        assert_eq!(read(&next).1, None);
    }
}

#[test]
fn a_question_is_read_as_the_contract_has_it() {
    let ask = |v: &Value| {
        question(v["ref"].as_str().unwrap(), |key| {
            Some(v["options"][key].as_str()?.to_owned())
        })
    };
    for (name, value) in examples("receiver-question.v1", "ok") {
        let want = match name {
            "identity-alone.json" => None,
            "pr-alone.json" => Some((12, vec![])),
            _ => Some((12, vec![7, 9])),
        };
        assert_eq!(ask(&value).unwrap(), want, "{name}");
    }
    for (name, value) in examples("receiver-question.v1", "bad") {
        assert!(ask(&value).is_err(), "{name}");
    }
    for (key, text) in [
        ("hgl-pr", ""),
        ("hgl-pr", "0"),
        ("hgl-pr", "+12"),
        ("hgl-issues", "7,"),
        ("hgl-issues", "07"),
    ] {
        let mut value = json!({"ref": "refs/lander/probe/q", "options": {"hgl-pr": "12"}});
        value["options"][key] = json!(text);
        assert!(ask(&value).is_err(), "{key}={text}");
    }
    for id in ["", "a/b", "a.b"] {
        assert!(ask(&json!({"ref": format!("refs/lander/probe/{id}")})).is_err());
    }
}

#[test]
fn an_answer_is_what_the_contract_has() {
    for (name, value) in examples("receiver-answer.v1", "ok") {
        let answer: Answer = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(json!(answer), value, "{name}");
    }
    for (name, value) in examples("receiver-answer.v1", "bad") {
        assert!(serde_json::from_value::<Answer>(value).is_err(), "{name}");
    }
}

#[test]
fn a_refusal_states_the_nonce_and_the_place_that_the_hub_passed() {
    let id = "receiver-refusal.v1";
    for (name, value) in examples(id, "ok") {
        let refusal: Refusal = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(json!(refusal), value, "{name}");
        // From the error, through the process that keeps the locks.
        let err = match refusal.hub.clone() {
            Some(passed) => anyhow::Error::from(passed),
            None => anyhow::anyhow!("{}", refusal.reason),
        };
        let stated = Refusal::of(&err).stated(refusal.nonce.as_ref());
        assert_eq!(stated, refusal, "{name}");
        let told = serde_json::to_string(&Refusal::of(&err)).unwrap();
        let told: Refusal = serde_json::from_str(&told).unwrap();
        let again = Refusal::of(&told.again().unwrap_err()).stated(refusal.nonce.as_ref());
        assert_eq!((again.nonce, again.hub), (refusal.nonce, refusal.hub));
        assert!(again.reason.ends_with(&refusal.reason), "{name}");
        assert_stated(id, &json!(stated));
    }
    let passed = Passed {
        stream: "EVT".into(),
        subject: "evt.builder.>".into(),
        after: 1,
        found: 2,
    };
    // `bad/hub-without-nonce`: not a line that the receiver can write.
    let alone = Refusal::of(&passed.into()).stated(None);
    assert_eq!(alone.hub, None);
    assert_stated(id, &json!(alone));
    let lines = anyhow::anyhow!("git failed: a\nb").context("not \"read\"");
    let line = serde_json::to_string(&Refusal::of(&lines)).unwrap();
    assert!(!line.contains('\n'), "{line}");
}

#[test]
fn the_three_gate_files_follow_the_published_contracts() {
    for id in [
        "file.unit.v1",
        "file.lander.landing.v1",
        "file.release.release.v1",
    ] {
        for kind in ["ok", "bad"] {
            for (name, body) in examples(id, kind) {
                assert_eq!(
                    crate::schema::accepts(id, &body),
                    kind == "ok",
                    "{id}/{name}"
                );
            }
        }
    }
}

#[test]
fn unit_train_admission_is_opt_in_and_refuses_a_rules_downgrade() {
    use crate::receiver::tests::config;
    use std::path::Path;
    let disabled = config("").unwrap();
    let enabled = config("judge_repository='Demo'\nunit_train_repositories=['Demo']").unwrap();
    for id in [
        "landing-attempt.v1",
        "landing-attempt.v2",
        "landing-attempt.v4",
    ] {
        for (name, body) in examples(id, "ok") {
            let mark = Mark::read(&format!("lander mark\n\n{body}\n"), |_, _| {}).unwrap();
            let Some(land) = mark.land else {
                assert_eq!(name, "mark-alone.json");
                continue;
            };
            let v4 = id == "landing-attempt.v4";
            let demo = Path::new("demo.git");
            assert_eq!(land.version(demo, &disabled).is_ok(), !v4, "{id}/{name}");
            assert_eq!(
                land.version(Path::new("elsewhere.git"), &enabled).is_ok(),
                !v4,
                "{id}/{name}"
            );
            assert_eq!(
                land.version(demo, &enabled).is_ok(),
                v4 || name == "override.json",
                "{id}/{name}"
            );
        }
    }
}

#[test]
fn scoped_marks_need_full_evidence_and_unambiguous_members() {
    for id in [
        "landing-attempt.v6",
        "landing-attempt.v7",
        "landing-attempt.v8",
        "landing-attempt.v9",
    ] {
        for kind in ["ok", "bad", "reader-bad"] {
            for (name, body) in examples(id, kind) {
                let mut named = None;
                let mark = Mark::read(&format!("lander mark\n\n{body}"), |nonce, scoped| {
                    named = Some((nonce.to_owned(), scoped))
                });
                assert_eq!(named, body["nonce"].as_str().map(|n| (n.to_owned(), true)));
                if kind == "ok" && name == "waive-gate.json" {
                    let Err(err) = mark else {
                        panic!("unverified waiver accepted");
                    };
                    assert_eq!(err.to_string(), "waiver verification is unavailable");
                    assert!(Refusal::of(&err).hub.is_none());
                    continue;
                }
                let pass = kind == "ok";
                assert_eq!(mark.is_ok(), pass, "{id}/{name}: {:?}", mark.as_ref().err());
                if pass {
                    let mark = mark.unwrap();
                    assert!(mark.tasks.is_some());
                    assert!(mark.land.unwrap().evidence().is_some());
                }
            }
        }
    }
}

#[test]
fn a_repository_group_of_one_has_its_own_version_and_admission() {
    use crate::receiver::{Update, tests::config, train::Landing};
    use std::path::Path;
    let read = |body: &Value| Mark::read(&format!("lander mark\n\n{body}"), |_, v2| assert!(v2));
    let (_, good) = examples("landing-attempt.v9", "ok").pop().unwrap();
    let mark = read(&good).unwrap();
    let mut tasks = mark.tasks.unwrap();
    assert!(tasks.group_of_one);
    let land = mark.land.unwrap();
    assert!(matches!(land, Landing::Train(_)));
    assert_eq!(land.inputs().len(), 1);

    let main = Update {
        name: "refs/heads/main".into(),
        old: good["land"]["base"].as_str().unwrap().into(),
        new: good["land"]["tip"].as_str().unwrap().into(),
    };
    let mut admit = |text: &str| {
        let result = tasks.destination(Path::new("demo.git"), &config(text).unwrap(), &main, &land);
        result.unwrap_err().to_string()
    };
    for closed in ["", "repository_train_repositories=['other']"] {
        assert_eq!(
            admit(closed),
            "repository train admission is not enabled",
            "{closed}"
        );
    }
    // The next check needs the settings file, which this test has not.
    assert_eq!(
        admit("repository_train_repositories=['Demo']"),
        "scoped landing requires local settings"
    );

    let (_, units) = examples("landing-attempt.v7", "ok")
        .into_iter()
        .find(|(name, _)| *name == "units.json")
        .unwrap();
    let (_, two) = examples("landing-attempt.v9", "reader-bad")
        .into_iter()
        .find(|(name, _)| *name == "two-members.json")
        .unwrap();
    for (key, value) in [
        ("mode", json!("units")),
        ("mode", json!("waiver")),
        ("gate", units["land"]["gate"].clone()),
        ("waiver", json!({})),
        ("group_proof", json!("full")),
        ("rules_rev", json!(31)),
        ("pr", json!(12)),
        ("issue", json!(7)),
    ] {
        let mut mixed = good.clone();
        mixed["land"][key] = value;
        assert!(read(&mixed).is_err(), "{key}");
    }
    // Each count has one version.
    for (mut body, v, valid) in [(good, 7, false), (two, 7, true)] {
        body["v"] = json!(v);
        match read(&body) {
            Ok(mark) => assert!(valid && !mark.tasks.unwrap().group_of_one),
            Err(err) => assert!(!valid, "{err:#}"),
        }
    }
}
