use super::*;

const RECEIVER: &str = "454349e422f05297191ead13e21d3db5";

fn line(source: bool) -> String {
    let (h, d) = ("a".repeat(40), "b".repeat(64));
    let source = match source {
        true => {
            format!(r#","source":{{"pr":12,"head":"{h}","visit":"{d}","facts":"{d}","new":1}}"#)
        }
        false => String::new(),
    };
    format!("remote: hgl-receiver {{\"receiver\":\"{RECEIVER}\"{source}}}        \n")
}

#[test]
fn an_answer_is_read_from_between_other_output() -> Result<()> {
    let noise = "remote: hello\n";
    let end = "error: failed to push some refs\n";
    let answer = Answer::read(&format!("{noise}{}{end}", line(true)), Some(12))?;
    assert_eq!(answer.receiver, RECEIVER);
    assert_eq!(answer.source.unwrap().pr, 12);
    assert!(Answer::read(&line(false), None)?.source.is_none());
    Ok(())
}

#[test]
fn an_answer_to_another_question_or_an_unreadable_one_is_none() {
    let of = |n: u64| line(true).replace("\"pr\":12", &format!("\"pr\":{n}"));
    for (output, pr) in [
        (String::new(), None),
        ("remote: hgl-receiver nonsense\n".into(), None),
        (line(false), Some(12)),
        (line(true), None),
        (of(13), Some(12)),
        (line(false).repeat(2), None),
        (line(false).replace("4543", "45"), None),
        (line(true).replace(&"b".repeat(64), "b"), Some(12)),
    ] {
        assert!(Answer::read(&output, pr).is_err(), "{output}");
    }
}

#[test]
fn a_refusal_belongs_to_its_attempt() {
    let refusal = "remote: hgl-refused {\"nonce\":\"n-1\",\"reason\":\"the hub changed\",\
        \"hub\":{\"stream\":\"EVT\",\"subject\":\"evt.builder.built\",\"after\":4,\"found\":7}}\n";
    let r = Refusal::read(refusal, "n-1").unwrap();
    assert_eq!(r.hub.unwrap().subject, "evt.builder.built");
    assert!(Refusal::read(refusal, "n-2").is_none());
    let nameless = "remote: hgl-refused {\"reason\":\"the mark states no valid attempt\"}\n";
    assert!(Refusal::read(nameless, "n-1").is_none());
    assert!(Refusal::read("fatal: the remote end hung up unexpectedly\n", "n-1").is_none());
}

#[test]
fn the_message_keeps_the_nanoseconds_and_a_fence_states_no_landing() -> Result<()> {
    let created = "2026-12-20T04:15:30.123456789Z";
    let land = Land {
        repo: None,
        issue: None,
        pr: 12,
        base: "a".repeat(40),
        head: "b".repeat(40),
        visit: "c".repeat(64),
        by: By::Rules,
        evidence: Some(Evidence {
            issues: vec![7],
            facts: "d".repeat(64),
            hub: vec![Bound {
                stream: "EVT".into(),
                subject: "evt.roles.receipt".into(),
                after: 4100,
                created: created.parse()?,
            }],
            settings: digest(b"[landing]\n"),
        }),
    };
    let attempt = Attempt::new(RECEIVER, "n-1", Some(land));
    let text = attempt.message()?;
    let json = text.strip_prefix("lander mark\n\n").unwrap();
    let v: serde_json::Value = serde_json::from_str(json)?;
    assert_eq!(v["land"]["evidence"]["hub"][0]["created"], created);
    assert_eq!((&v["v"], &v["land"]["by"]), (&1.into(), &"rules".into()));
    assert_eq!(Attempt::of_message(&text)?, attempt);
    let fence = Attempt::new(RECEIVER, "n-2", None).message()?;
    assert!(!fence.contains("land\":"), "{fence}");
    Ok(())
}

#[test]
fn a_question_names_its_issues_by_commas() {
    assert_eq!(question(12, &[7, 9]), ["hgl-pr=12", "hgl-issues=7,9"]);
    assert_eq!(question(12, &[]), ["hgl-pr=12", "hgl-issues="]);
}

macro_rules! example {
    ($path:literal) => {
        serde_json::from_str::<serde_json::Value>(include_str!(concat!(
            "../../../../contracts/",
            $path,
            ".json"
        )))
        .unwrap()
    };
}

#[test]
fn flow_marks_keep_the_exact_decision_including_supporting_waivers() -> Result<()> {
    for good in [
        example!("lander/landing-attempt.v5.examples/ok/flow-with-waiver"),
        example!("lander/landing-attempt.v5.examples/ok/units-gate"),
        example!("lander/landing-attempt.v5.examples/ok/train-tested-waiver"),
    ] {
        let Mark::Train(train) = Mark::read(&format!("lander mark\n\n{good}\n"))? else {
            panic!("expected a flow train");
        };
        assert_eq!(serde_json::to_value(&train)?, good);
        for member in &train.land.members {
            let audit = member.audit()?.unwrap();
            let event = serde_json::json!({"mark":"rules","units":[],"judged":audit,
                "merge":{"previous_main":train.land.base,"merge_commit":member.merge,
                    "resulting_main":train.land.tip}});
            assert!(schema::accepts("evt.lander.landed.v1", &event));
            if train.nonce == "flow-waived-train" {
                let tests: Vec<_> = audit["exceptions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|x| x["proof"] == "tested")
                    .collect();
                assert_eq!(tests.len(), if member.pr == 14 { 2 } else { 1 });
                if member.pr == 14 {
                    assert_eq!(tests[0]["kind"], "omitted");
                }
                let waived = tests.last().unwrap();
                assert_eq!(waived["kind"], "waived");
                assert_eq!(waived["by"], "operator");
                assert!(waived["until"].is_string());
            }
        }
    }
    Ok(())
}

#[test]
fn earlier_marks_ignore_flow_extensions_and_keep_the_original_gate() -> Result<()> {
    for old in [
        example!("lander/landing-attempt.v2.examples/ok/train"),
        example!("lander/landing-attempt.v4.examples/ok/one-member"),
    ] {
        let mut extended = old.clone();
        extended["land"]["rules_rev"] = "unrelated".into();
        extended["land"]["repo"] = "other".into();
        extended["land"]["mode"] = 7.into();
        extended["land"]["hold_labels"] = serde_json::json!([]);
        extended["land"]["members"][0]["issue"] = 123.into();
        extended["land"]["members"][0]["judged"] = serde_json::json!({"needs":[]});
        let train = Train::read(extended)?;
        assert!(train.needs_gate());
        assert_eq!(serde_json::to_value(train)?, old);
    }
    let mut single = example!("lander/landing-attempt.v1.examples/ok/rules");
    single["land"]["repo"] = 5.into();
    single["land"]["issue"] = "unrelated".into();
    let land = Attempt::of_message(&format!("lander mark\n\n{single}\n"))?
        .land
        .unwrap();
    assert_eq!((land.repo, land.issue), (None, None));
    Ok(())
}

#[test]
fn scoped_marks_are_read_whole_with_the_task_of_each_member() -> Result<()> {
    let read = |v: &Value| Mark::read(&format!("lander mark\n\n{v}\n"));
    let good = example!("lander/landing-attempt.v6.examples/ok/rules");
    let Mark::Single(single) = read(&good)? else {
        panic!("expected a single landing");
    };
    assert_eq!(serde_json::to_value(&single)?, good);
    assert_eq!(Attempt::of_message(&single.message()?)?, single);
    let land = single.land.clone().unwrap();
    assert!(land.is_of("Demo") && !land.is_of("other"));
    let again = Attempt::scoped(&single.receiver, &single.nonce, land, "demo", 7);
    assert_eq!(again, single);

    for (good, tasks) in [
        (
            example!("lander/landing-attempt.v7.examples/ok/units"),
            &[7, 13][..],
        ),
        (
            example!("lander/landing-attempt.v7.examples/ok/train"),
            &[7, 13],
        ),
        (
            example!("lander/landing-attempt.v7.examples/ok/one-member"),
            &[7],
        ),
        (
            example!("lander/landing-attempt.v9.examples/ok/one-member"),
            &[7],
        ),
    ] {
        let Mark::Train(train) = read(&good)? else {
            panic!("expected a train");
        };
        assert_eq!(serde_json::to_value(&train)?, good);
        assert_eq!(Train::read(serde_json::to_value(&train)?)?, train);
        assert!(train.message().is_ok() && train.needs_gate());
        let named: Vec<_> = train
            .land
            .members
            .iter()
            .map(|m| m.issue.unwrap())
            .collect();
        assert_eq!(named, tasks);
    }
    Ok(())
}

#[test]
fn a_scoped_mark_without_its_scope_or_a_bound_is_refused() {
    let refused = |v: &Value| Mark::read(&format!("lander mark\n\n{v}\n")).is_err();
    let single = example!("lander/landing-attempt.v6.examples/ok/rules");
    let units = example!("lander/landing-attempt.v7.examples/ok/units");
    for bad in [
        example!("lander/landing-attempt.v6.examples/reader-bad/no-turn-bound"),
        example!("lander/landing-attempt.v7.examples/reader-bad/mixed-evt-creation"),
        example!("lander/landing-attempt.v7.examples/reader-bad/repeated-pr"),
        // The receiver refuses this mode, so no landing has it.
        example!("lander/landing-attempt.v7.examples/ok/waive-gate"),
        example!("lander/landing-attempt.v9.examples/bad/compile-proof"),
        example!("lander/landing-attempt.v9.examples/bad/explicit-gate"),
        example!("lander/landing-attempt.v9.examples/bad/no-task"),
        example!("lander/landing-attempt.v9.examples/bad/unit-mode"),
        example!("lander/landing-attempt.v9.examples/reader-bad/no-run-bound"),
        example!("lander/landing-attempt.v9.examples/reader-bad/tip-differs-from-merge"),
        example!("lander/landing-attempt.v9.examples/reader-bad/two-members"),
    ] {
        assert!(refused(&bad), "{bad}");
    }
    // The count of the members and the version have to agree.
    let whole = example!("lander/landing-attempt.v9.examples/ok/one-member");
    let mut other = whole.clone();
    other["v"] = 7.into();
    assert!(!refused(&whole) && refused(&other));
    for good in [&single, &units, &whole] {
        assert!(!refused(good));
        let count = good["land"]["evidence"]["hub"].as_array().unwrap().len();
        for i in 0..count {
            let mut bad = good.clone();
            let rows = bad["land"]["evidence"]["hub"].as_array_mut().unwrap();
            let gone = rows.remove(i);
            let subject = gone["subject"].as_str().unwrap();
            // One work record of several can go: the saved proofs name them all.
            let work = subject.contains("doc_builder") || subject.contains("doc_tester");
            if !work {
                assert!(refused(&bad), "{subject}");
            }
        }
    }
    // The evidence counts only on its own stream, and work only by its exact key.
    for good in [&single, &units, &whole] {
        for (subject, field, value) in [
            ("evt.bridge.turn", "stream", "OTHER"),
            ("evt.bridge.turn", "stream", "KV_doc_rules"),
            ("$KV.doc_rules.rules", "stream", "EVT"),
            ("$KV.doc_rules.rules", "stream", "KV_doc_lander"),
            ("$KV.doc_owner.thread.", "stream", "KV_doc_forge"),
            ("$KV.doc_forge.risk.", "stream", "KV_doc_owner"),
            ("$KV.doc_builder.build.", "stream", "KV_doc_tester"),
            ("$KV.doc_tester.run.", "stream", "KV_doc_builder"),
            (
                "$KV.doc_builder.build.",
                "subject",
                "$KV.doc_builder.build.>",
            ),
            (
                "$KV.doc_builder.build.",
                "subject",
                "$KV.doc_builder.build.*",
            ),
            (
                "$KV.doc_builder.build.",
                "subject",
                "$KV.doc_builder.build.other",
            ),
            ("$KV.doc_tester.run.", "subject", "$KV.doc_tester.run.>"),
        ] {
            let mut bad = good.clone();
            let rows = bad["land"]["evidence"]["hub"].as_array_mut().unwrap();
            let row = rows
                .iter_mut()
                .find(|b| b["subject"].as_str().unwrap().starts_with(subject))
                .unwrap();
            row[field] = value.into();
            assert!(refused(&bad), "{subject} {value}");
        }
    }
    // The architect's bar adds the objection without the designer's read.
    for good in [&single, &units, &whole] {
        let mut barred = good.clone();
        let rows = barred["land"]["evidence"]["hub"].as_array_mut().unwrap();
        let mut objection = rows[0].clone();
        assert_eq!(objection["stream"], "EVT");
        objection["subject"] = "evt.roles.blocked".into();
        rows.push(objection);
        assert!(!refused(&barred));
        let rows = barred["land"]["evidence"]["hub"].as_array_mut().unwrap();
        rows.last_mut().unwrap()["stream"] = "OTHER".into();
        assert!(refused(&barred));
    }
    // A scope that the typed mark would drop.
    for (field, value) in [("pr", 12), ("issue", 7)] {
        let mut bad = units.clone();
        bad["land"][field] = value.into();
        assert!(refused(&bad), "{field}");
    }
    let mut member = units.clone();
    member["land"]["members"][1]["repo"] = "Demo".into();
    assert!(!refused(&member));
    member["land"]["members"][1]["repo"] = "other".into();
    assert!(refused(&member));
    let mut mixed = single;
    mixed["land"]["members"] = serde_json::json!([]);
    assert!(refused(&mixed));
    let mut one = example!("lander/landing-attempt.v7.examples/ok/one-member");
    one["land"]["mode"] = "repository".into();
    one["land"].as_object_mut().unwrap().remove("gate");
    assert!(refused(&one));
    // The designer's read rests on three subjects.
    let mut half = units;
    let mut read = half["land"]["evidence"]["hub"][0].clone();
    read["subject"] = "evt.roles.done".into();
    let rows = half["land"]["evidence"]["hub"].as_array_mut().unwrap();
    rows.push(read);
    assert!(refused(&half));
}

#[test]
fn flow_risk_uses_the_key_token_but_waivers_name_the_repository() -> Result<()> {
    let mut mark = example!("lander/landing-attempt.v5.examples/ok/flow-with-waiver");
    let land = &mut mark["land"];
    land["repo"] = "demo.one_two".into();
    land["members"][0]["judged"]["needs"][1]["waiver"]["value"]["repo"] = "demo.one_two".into();
    land["evidence"]["hub"][3]["subject"] = "$KV.doc_forge.risk.demo_2eone_5ftwo.12".into();
    let train = Train::read(mark.clone())?;
    train.check_repo("demo.one_two")?;
    mark["land"]["evidence"]["hub"][3]["subject"] = "$KV.doc_forge.risk.demo.one_two.12".into();
    assert!(Train::read(mark).is_err());
    Ok(())
}

#[test]
fn flow_recovery_rejects_mixed_revisions_tasks_and_missing_support() {
    assert!(
        Train::read(example!(
            "lander/landing-attempt.v5.examples/reader-bad/row-revision-mismatch"
        ))
        .is_err()
    );
    let mut holds = example!("lander/landing-attempt.v5.examples/ok/units-gate");
    holds["land"]["hold_labels"] = serde_json::json!([]);
    assert!(Train::read(holds).is_err());
    let mut omitted = example!("lander/landing-attempt.v5.examples/ok/flow-with-waiver");
    omitted["land"]["hold_labels"] = serde_json::json!([]);
    assert!(Train::read(omitted).is_ok_and(|train| !train.needs_gate()));
    let good = example!("lander/landing-attempt.v5.examples/ok/train-tested-waiver");
    for path in [
        "/land/rules_rev",
        "/land/members/0/issue",
        "/land/members/1/judged/omitted/0/set/rev",
    ] {
        let mut bad = good.clone();
        *bad.pointer_mut(path).unwrap() = 99.into();
        assert!(Train::read(bad).is_err(), "{path}");
    }
    let mut bad = good;
    bad["land"]["members"][1]["judged"]
        .as_object_mut()
        .unwrap()
        .remove("tested_waiver");
    assert!(Train::read(bad).is_err());
}

#[test]
fn a_train_never_reads_as_a_single_or_a_fence() -> Result<()> {
    let good = example!("lander/landing-attempt.v2.examples/ok/train");
    let message = |v: &Value| format!("lander mark\n\n{v}\n");
    let Mark::Train(train) = Mark::read(&message(&good))? else {
        panic!("expected train")
    };
    let steps: Vec<_> = train
        .steps()
        .map(|(base, m)| (base.to_owned(), m.pr))
        .collect();
    assert_eq!(steps, [("a".repeat(40), 12), ("c".repeat(40), 14)]);
    assert!(Attempt::of_message(&message(&good)).is_err());
    for (key, value) in [
        ("/v", Value::from(3)),
        ("/land/by", Value::from("override")),
        ("/land/tip", Value::from("c".repeat(40))),
        ("/land/members/1/pr", Value::from(12)),
        ("/land/members/1/visit", Value::Null),
        (
            "/land/members",
            serde_json::json!([good["land"]["members"][1]]),
        ),
        (
            "/land/evidence/hub/1/subject",
            Value::from("evt.roles.other"),
        ),
    ] {
        let mut bad = good.clone();
        *bad.pointer_mut(key).unwrap() = value;
        assert!(Mark::read(&message(&bad)).is_err(), "{key}");
    }
    let mut future = Attempt::new(RECEIVER, "fence", None);
    future.v = 3;
    assert!(Mark::read(&message(&serde_json::to_value(future)?)).is_err());
    Ok(())
}

#[test]
fn an_attempt_reads_as_its_contract_has_it_and_breaks_none() -> Result<()> {
    for example in [
        example!("lander/landing-attempt.v1.examples/ok/rules"),
        example!("lander/landing-attempt.v1.examples/ok/no-issues"),
        example!("lander/landing-attempt.v1.examples/ok/mark-alone"),
        example!("lander/landing-attempt.v1.examples/ok/override"),
    ] {
        let attempt: Attempt = serde_json::from_value(example.clone())?;
        let text = attempt.message()?;
        assert_eq!(Attempt::of_message(&text)?, attempt);
        let json = text.strip_prefix("lander mark\n\n").unwrap();
        let mut stated: serde_json::Value = serde_json::from_str(json)?;
        // No issue is stated as an empty list, which the contract reads the same.
        if let Some(evidence) = stated.pointer_mut("/land/evidence")
            && evidence["issues"] == serde_json::json!([])
        {
            evidence.as_object_mut().unwrap().remove("issues");
        }
        // The same time may have more digits.
        let mut example = example;
        for v in [&mut stated, &mut example] {
            let places = v.pointer_mut("/land/evidence/hub");
            for b in places.into_iter().flat_map(|h| h.as_array_mut().unwrap()) {
                let created: Time = b["created"].as_str().unwrap().parse()?;
                b["created"] = created.timestamp_nanos_opt().into();
            }
        }
        assert_eq!(stated, example);
    }

    let good = example!("lander/landing-attempt.v1.examples/ok/rules");
    let mut bad: Attempt = serde_json::from_value(good)?;
    // An override with evidence, and the rules without.
    let mut mixed = bad.clone();
    mixed.land.as_mut().unwrap().by = By::Override;
    assert!(mixed.message().is_err());
    let land = mixed.land.as_mut().unwrap();
    (land.by, land.evidence) = (By::Rules, None);
    assert!(mixed.message().is_err());
    bad.land.as_mut().unwrap().visit = "4c94".into();
    let why = bad.message().unwrap_err().to_string();
    assert_eq!(why, "the attempt breaks landing-attempt.v1");
    Ok(())
}

#[test]
fn a_question_is_one_of_its_contract() {
    for (pr, issues, example) in [
        (
            12,
            &[7, 9][..],
            example!("forge/receiver-question.v1.examples/ok/pr-and-issues"),
        ),
        (
            12,
            &[],
            example!("forge/receiver-question.v1.examples/ok/pr-alone"),
        ),
    ] {
        let asked: serde_json::Map<_, _> = question(pr, issues)
            .iter()
            .map(|o| o.split_once('=').unwrap())
            .map(|(k, v)| (k.to_owned(), v.into()))
            .collect();
        assert_eq!(example["options"], serde_json::Value::Object(asked));
    }
}

#[test]
fn answers_and_refusals_are_read_as_their_contracts_have_them() -> Result<()> {
    let answer = |v: &serde_json::Value, pr| Answer::read(&format!("remote: {ANSWER}{v}\n"), pr);
    let source = example!("forge/receiver-answer.v1.examples/ok/source");
    let read = answer(&source, Some(12))?.source.unwrap();
    assert_eq!(read.visit, source["source"]["visit"]);
    assert_eq!(read.facts, source["source"]["facts"]);
    let alone = example!("forge/receiver-answer.v1.examples/ok/identity-alone");
    assert_eq!(answer(&alone, None)?.receiver, alone["receiver"]);
    for bad in [
        example!("forge/receiver-answer.v1.examples/bad/no-receiver"),
        example!("forge/receiver-answer.v1.examples/bad/source-without-facts"),
        example!("forge/receiver-answer.v1.examples/bad/source-without-head"),
        example!("forge/receiver-answer.v1.examples/bad/source-without-visit"),
    ] {
        let pr = bad.pointer("/source/pr").and_then(|v| v.as_u64());
        assert!(answer(&bad, pr).is_err(), "{bad}");
    }

    let refusal =
        |v: &serde_json::Value| Refusal::read(&format!("remote: {REFUSED}{v}\n"), "n-0001");
    let hub = example!("forge/receiver-refusal.v1.examples/ok/hub-changed");
    let read = refusal(&hub).unwrap();
    assert_eq!(serde_json::to_value(read.hub)?, hub["hub"]);
    let other = example!("forge/receiver-refusal.v1.examples/ok/another-reason");
    let read = refusal(&other).unwrap();
    assert_eq!(
        (read.reason.into(), read.hub),
        (other["reason"].clone(), None)
    );
    for none in [
        example!("forge/receiver-refusal.v1.examples/ok/attempt-unreadable"),
        example!("forge/receiver-refusal.v1.examples/bad/no-reason"),
        example!("forge/receiver-refusal.v1.examples/bad/hub-without-after"),
        example!("forge/receiver-refusal.v1.examples/bad/hub-without-found"),
        example!("forge/receiver-refusal.v1.examples/bad/hub-without-nonce"),
        example!("forge/receiver-refusal.v1.examples/bad/hub-without-stream"),
        example!("forge/receiver-refusal.v1.examples/bad/hub-without-subject"),
    ] {
        assert!(refusal(&none).is_none(), "{none}");
    }
    Ok(())
}

#[test]
fn a_v2_refusal_reports_the_blocking_place() -> Result<()> {
    let blocked =
        example!("forge/receiver-refusal.v2.examples/ok/member-turn-after-unrelated-turns");
    let unreadable = example!("forge/receiver-refusal.v2.examples/ok/unreadable-place");
    let line = |prefix: &str, body: &Value| format!("remote: {prefix}{body}\n");
    let refusal = line(REFUSED_V2, &blocked);
    let read = Refusal::read(&refusal, "scoped-units").unwrap();
    assert_eq!(read.action(false, true), "judge again");
    assert_eq!(serde_json::to_value(read.hub)?, blocked["hub"]);
    assert!(Refusal::read(&refusal, "another-attempt").is_none());
    let other = Refusal::read(&line(REFUSED_V2, &unreadable), "scoped-units").unwrap();
    assert_eq!(Value::from(other.reason), unreadable["reason"]);
    assert!(other.hub.is_none());
    assert!(Refusal::read(&line("hgl-refused-v3 ", &blocked), "scoped-units").is_none());
    for bad in [
        example!("forge/receiver-refusal.v2.examples/bad/hub-without-found"),
        example!("forge/receiver-refusal.v2.examples/bad/no-nonce"),
    ] {
        assert!(Refusal::read(&line(REFUSED_V2, &bad), "scoped-units").is_none());
    }
    Ok(())
}

#[test]
fn a_missing_repository_needs_a_single_receiver_diagnostic() {
    let missing = "remote: Error: the forge has no repository 7";
    let refusal = NoAnswer(format!("{missing}    \nerror: failed to push\n"));
    assert!(refusal.missing_repository());
    assert!(!refusal.lasts(12));
    for text in [
        format!("{missing}x"),
        format!("{missing}\nremote: Error: database is locked"),
        "remote: Error: cannot check whether the forge has no repository 7".into(),
    ] {
        assert!(!NoAnswer(text).missing_repository());
    }
}

/// As the receiver prints an error, and Git passes it on.
#[test]
fn only_a_refusal_that_stays_is_kept() {
    let lasts = |why: &str, cause: &str| {
        let why = why.to_owned();
        let e = match cause {
            "" => anyhow::Error::msg(why),
            cause => anyhow::Error::msg(cause.to_owned()).context(why),
        };
        let lines = format!("Error: {e:?}");
        let lines: String = lines.lines().map(|l| format!("remote: {l}\n")).collect();
        NoAnswer(format!("{lines}error: failed to push some refs\n")).lasts(12)
    };
    let gone = "the source branch refs/heads/a is gone";
    let bare = "the source branch has no history";
    let full = "Too many open files (os error 24)";
    for (why, cause) in [
        ("pull request 12 is not open onto main", ""),
        ("pull request 12 has no source branch", ""),
        (gone, "git failed: fatal: Needed a single revision"),
        (bare, "No such file or directory (os error 2)"),
        (
            "the source branch's history is empty or expired: push a new commit to it",
            "",
        ),
    ] {
        assert!(lasts(why, cause), "{why}");
    }
    for (why, cause) in [
        ("", ""),
        ("the forge has no repository 7", ""),
        ("pull request 13 is not open onto main", ""),
        ("the source branch still moves: ask again", ""),
        ("the branch history does not end at the head", ""),
        (gone, full),
        (bare, full),
        ("database is locked", ""),
    ] {
        assert!(!lasts(why, cause), "{why}");
    }
    assert!(!NoAnswer("fatal: the remote end hung up unexpectedly\n".into()).lasts(12));
}

#[test]
fn a_unit_train_keeps_the_complete_accepted_gate_even_for_one_member() -> Result<()> {
    for good in [
        example!("lander/landing-attempt.v4.examples/ok/units"),
        example!("lander/landing-attempt.v4.examples/ok/one-member"),
    ] {
        let text = format!("lander mark\n\n{good}\n");
        assert!(Attempt::of_message(&text).is_err());
        let Mark::Train(train) = Mark::read(&text)? else {
            panic!("expected unit train");
        };
        assert_eq!(serde_json::to_value(&train)?, good);
        let Mark::Train(reread) = Mark::read(&train.message()?)? else {
            panic!("expected unit train");
        };
        assert_eq!(reread, train);
        let mut other = good;
        other["land"]["gate"][0]["build"] = 3999.into();
        assert_ne!(train, Train::read(other)?);
    }
    let old = example!("lander/landing-attempt.v2.examples/ok/train");
    let mut extended = old.clone();
    extended["land"]["gate"] = "unknown".into();
    assert_eq!(Train::read(old)?, Train::read(extended)?);
    Ok(())
}

#[test]
fn a_unit_train_refuses_incomplete_or_ambiguous_evidence() {
    macro_rules! reject {
        ($($name:literal),+) => {
            $(assert!(Train::read(serde_json::from_str(include_str!(concat!(
                "../../../../contracts/lander/landing-attempt.v4.examples/bad/", $name, ".json"
            ))).unwrap()).is_err(), $name);)+
        }
    }
    reject!(
        "empty-gate",
        "empty-members",
        "invalid-platform",
        "no-build",
        "no-gate",
        "no-hub",
        "no-settings",
        "no-tree",
        "no-unit",
        "no-verdict",
        "no-visit",
        "waiver",
        "zero-build",
        "zero-verdict"
    );
    let good = example!("lander/landing-attempt.v4.examples/ok/units");
    for (path, bad) in [
        ("/land/gate/1/platform", "linux-x86_64".into()),
        ("/land/gate/1/build", 4002.into()),
        ("/land/gate/1/verdict", 4000.into()),
        ("/land/evidence/hub/8/after", 4004.into()),
        ("/land/evidence/hub/10/after", 4005.into()),
        (
            "/land/evidence/hub/10/created",
            "2026-12-22T04:15:30Z".into(),
        ),
        ("/land/evidence/hub/6/subject", "evt.forge.other".into()),
        ("/land/evidence/hub/7/subject", "evt.forge.pr".into()),
        ("/land/members/1/pr", 12.into()),
        ("/land/members/0/merge", good["land"]["tip"].clone()),
    ] {
        let mut value = good.clone();
        *value.pointer_mut(path).unwrap() = bad;
        assert!(Train::read(value).is_err(), "{path}");
    }
}

#[test]
fn flow_refusals_preserve_the_member_and_reason_and_explain_what_follows() {
    for (reason, changed, action) in [
        ("rules_rev expected 44, received 43", true, "judge again"),
        ("PR 12 reviewed waiver expired", true, "judge again"),
        (
            "PR 12 no-hold repository frozen",
            false,
            "wait, then judge again",
        ),
        (
            "PR 12 no-finding blocking review",
            false,
            "wait, then judge again",
        ),
        (
            "PR 12 tested missing evt.builder.built",
            false,
            "wait, then judge again",
        ),
        (
            "PR 12 row revision expected 40, received 41",
            false,
            "wait, then judge again",
        ),
        ("unreadable EVT place 4200", false, "wait, then judge again"),
    ] {
        let output = format!(
            "remote: {REFUSED_V2}{}",
            serde_json::json!({"nonce":"mine","reason":reason})
        );
        let refusal = Refusal::read(&output, "mine").unwrap();
        assert_eq!(refusal.reason, reason);
        assert_eq!(refusal.action(changed, false), action);
        assert_eq!(refusal.action(false, true), "ask the operator");
    }
}
