//! Restore through the same dispatch document and queue as a successor.
use super::*;
use hgl_ai_kit::{Place, hub::memory::MemoryHub};

fn dispatch(single: bool) -> Result<Kept> {
    let mark = if single {
        include_str!(
            "../../../../../contracts/lander/landing-attempt.v4.examples/ok/one-member.json"
        )
    } else {
        include_str!("../../../../../contracts/lander/landing-attempt.v4.examples/ok/units.json")
    };
    from_mark(mark)
}

fn from_mark(mark: &str) -> Result<Kept> {
    let train = attempt::Train::read(serde_json::from_str(mark)?)?;
    let passes = train.land.gate.as_deref().unwrap_or_default();
    let mut kept = Kept::empty("demo")?;
    let mut prefix = Vec::new();
    for (base, m) in train.steps() {
        let mut req: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/lander/req.lander.land.v1.examples/ok/coordinator-task.json"
        ))?;
        req["env"]["id"] = json!(format!("ask-{}", m.pr));
        req["env"]["about"] =
            json!({"repo":"demo","pr":m.pr,"head":m.head,"issue":m.issue.unwrap_or(7)});
        let msg = Message::decode(&serde_json::to_vec(&req)?, Place::new("REQ", m.pr))
            .map_err(anyhow::Error::msg)?;
        kept.queue.apply(&msg, Time::UNIX_EPOCH)?;
        let ask = kept.queue.asks().last().unwrap().clone();
        let staged = Staged {
            pr: m.pr,
            main: base.into(),
            head: m.head.clone(),
            tree: if m.merge == train.land.tip {
                train.land.tree.clone()
            } else {
                "9".repeat(40)
            },
            merge: m.merge.clone(),
        };
        let unit = if m.pr == 12 { "alpha" } else { "bravo" };
        let target = GateUnit {
            unit: unit.into(),
            platforms: passes
                .iter()
                .filter(|p| p.unit == unit)
                .map(|p| p.platform.clone())
                .collect(),
        };
        if train.needs_gate() {
            kept.train.push(Admission {
                request: ask.request.clone(),
                visit: m.visit.clone(),
                after: 10,
                moved: None,
                staged: staged.clone(),
                overlaps: vec![],
                targets: vec![target.clone()],
                recipe_wait: None,
            });
        }
        prefix.push(Reviewed {
            ask,
            staged,
            unit: train.needs_gate().then_some(target),
            read: None,
            review: Judgement {
                judged: m.audit()?,
                revision: train.land.rules_rev.or(Some(31)),
                outcome: Outcome::Waived { tier: 1 },
            },
        });
    }
    if train.needs_gate() {
        kept.train_gate = Some(TrainGate {
            members: kept.train.clone(),
            platforms: vec![],
            search: None,
            restart: None,
            sent: None,
        });
        kept.train_place = true;
    }
    let proofs = passes
        .iter()
        .enumerate()
        .map(|(i, pass)| {
            let n = i as u64 + 1;
            Proved {
                unit: pass.unit.clone(),
                platform: pass.platform.clone(),
                build: pass.build,
                verdict: pass.verdict,
                main: None,
                records: BTreeMap::from([
                    (
                        format!("doc.builder.build.20261222-120000-ab000{n}"),
                        870 + n,
                    ),
                    (format!("doc.tester.run.20261222-120000-cd000{n}"), 512 + n),
                ]),
            }
        })
        .collect();
    let last = prefix.pop().unwrap();
    kept.attempt = Some(Record {
        ask: kept.queue.begin(&last.ask)?,
        staged: last.staged,
        unit: last.unit.unwrap_or_else(|| GateUnit {
            unit: crate::plan::REPOSITORY.into(),
            platforms: vec![],
        }),
        review: last.review,
        read: None,
        state: State::Landed,
        over: None,
        scoped: None,
        primary: train.receiver.clone(),
        nonce: train.nonce.clone(),
        mark: "8".repeat(40),
        proofs,
        train: Some(Box::new(SavedTrain {
            stack: false,
            mirror_refs: Vec::new(),
            attempt: train,
            prefix,
            overlaps: vec![],
            remaining: true,
            aside: None,
        })),
    });
    Ok(kept)
}

#[tokio::test(start_paused = true)]
async fn takeover_replays_the_original_units_suffix_and_receipt_after_each_event() -> Result<()> {
    for single in [true, false] {
        let mut kept = dispatch(single)?;
        let record = kept.attempt.as_mut().unwrap();
        let train = &mut record.train.as_mut().unwrap().attempt;
        let (memory, _) = MemoryHub::scripted();
        let hub = memory.connect("lander");
        let evt = hub.stream_state("evt.forge.pr").await?;
        for b in &mut train.land.evidence.hub {
            if b.stream == "EVT" {
                b.created = evt.created;
                if b.subject == "evt.forge.pr" {
                    b.after = evt.last;
                }
            }
        }
        let count = if single { 1 } else { 2 };
        let staged = kept.attempt.clone().unwrap();
        kept.remember_refs(&staged);
        assert!(kept.unstage.is_empty());
        let raw = kept.value()?;
        for cut in 0..=count {
            let restored = Journal::restore("demo", &raw)?;
            assert_eq!(restored.value()?, raw);
            let record = restored.attempt.unwrap();
            let events = record.events()?;
            assert_eq!(events.len(), count);
            let first = &events[0].body;
            assert_eq!(
                first["units"],
                json!([{"unit":"alpha","platforms":["linux-x86_64","macos-arm64"]}])
            );
            if !single {
                assert_eq!(first["train_remaining"]["members"][0]["pr"], 14);
                assert_eq!(first["train_remaining"]["members"][0]["request"], "ask-14");
                assert_eq!(first["train_remaining"]["after"], evt.last);
                assert_eq!(
                    events[1].body["units"],
                    json!([{"unit":"bravo","platforms":["linux-x86_64"]}])
                );
                assert_eq!(
                    first["merge"]["merge_commit"],
                    events[1].body["merge"]["previous_main"]
                );
            }
            assert!(events.last().unwrap().body.get("train_remaining").is_none());
            for event in events.into_iter().take(cut) {
                state_once(&hub, event).await?;
            }
            assert_eq!(memory.stored().len(), cut);
        }
        let record = Journal::restore("demo", &raw)?.attempt.unwrap();
        for event in record.events()? {
            state_once(&hub, event).await?;
        }
        assert_eq!(memory.stored().len(), count);
        record.archive_overlaps(&hub).await?;
        record.archive_overlaps(&hub).await?;
        let key = publication_key("demo", &record.staged.merge)?;
        let receipt = hub.doc_get(&key).await?.unwrap();
        assert_eq!(receipt.value["members"].as_array().unwrap().len(), count);
    }
    Ok(())
}

#[test]
fn flow_restart_keeps_tasks_and_exceptions_with_or_without_a_gate() -> Result<()> {
    for mark in [
        include_str!(
            "../../../../../contracts/lander/landing-attempt.v5.examples/ok/units-gate.json"
        ),
        include_str!(
            "../../../../../contracts/lander/landing-attempt.v5.examples/ok/train-tested-waiver.json"
        ),
        include_str!(
            "../../../../../contracts/lander/landing-attempt.v5.examples/ok/flow-with-waiver.json"
        ),
    ] {
        let mut raw = from_mark(mark)?.value()?;
        let kept = Journal::restore("demo", &raw)?;
        assert_eq!(kept.value()?, raw);
        let record = kept.attempt.unwrap();
        let train = &record.train.as_ref().unwrap().attempt;
        let events = record.events()?;
        if events.len() == 2 {
            assert_eq!(events[0].body["train_remaining"]["members"][0]["issue"], 13);
        }
        for (event, member) in events.iter().zip(&train.land.members) {
            let id = landed_id("demo", member.pr, &member.merge);
            assert_eq!(event.id.as_deref(), Some(id.as_str()));
            assert_eq!(event.about.as_ref().unwrap().issue, member.issue);
            assert_eq!(event.body["judged"], member.audit()?.unwrap());
        }
        raw["attempt"]["review"]["judged"]["exceptions"] =
            json!([{"proof":"signed","kind":"omitted"}]);
        assert!(Journal::restore("demo", &raw).is_err());
    }
    Ok(())
}

#[test]
fn a_scoped_restart_keeps_each_task_and_refuses_another_decision() -> Result<()> {
    for mark in [
        include_str!("../../../../../contracts/lander/landing-attempt.v7.examples/ok/units.json"),
        include_str!(
            "../../../../../contracts/lander/landing-attempt.v7.examples/ok/one-member.json"
        ),
    ] {
        let raw = from_mark(mark)?.value()?;
        let kept = Journal::restore("demo", &raw)?;
        assert_eq!(kept.value()?, raw);
        let record = kept.attempt.unwrap();
        let members = &record.train.as_ref().unwrap().attempt.land.members;
        for (event, member) in record.events()?.iter().zip(members) {
            assert_eq!(event.about.as_ref().unwrap().issue, member.issue);
            assert!(event.body.get("judged").is_none());
        }
        for (path, value) in [
            ("/attempt/train/remaining", json!(false)),
            ("/attempt/train/attempt/land/members/0/issue", json!(99)),
            ("/attempt/train/attempt/land/mode", json!("repository")),
            ("/attempt/train/attempt/land/repo", json!("other")),
        ] {
            let mut bad = raw.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(Journal::restore("demo", &bad).is_err(), "{path}");
        }
    }
    Ok(())
}

#[test]
fn a_scoped_repository_train_matches_only_a_gate_of_the_repository() -> Result<()> {
    let mut kept = from_mark(include_str!(
        "../../../../../contracts/lander/landing-attempt.v7.examples/ok/train.json"
    ))?;
    let mut gate = kept.train_gate.take().unwrap();
    let train = &kept
        .attempt
        .as_ref()
        .unwrap()
        .train
        .as_ref()
        .unwrap()
        .attempt;
    assert!(!gate.matches_mark(train));
    for member in &mut gate.members {
        member.targets.clear();
    }
    gate.platforms = vec!["linux-x86_64".into()];
    assert!(gate.matches_mark(train));
    Ok(())
}

/// A landed repository train of one, with its v9 mark and its gate on the merge.
fn repository_of_one() -> Result<Kept> {
    let mut kept = from_mark(include_str!(
        "../../../../../contracts/lander/landing-attempt.v9.examples/ok/one-member.json"
    ))?;
    let platforms = vec!["linux-x86_64".to_owned()];
    kept.train[0].targets.clear();
    let gate = kept.train_gate.as_mut().unwrap();
    gate.members[0].targets.clear();
    gate.platforms.clone_from(&platforms);
    let record = kept.attempt.as_mut().unwrap();
    record.unit = GateUnit {
        unit: crate::plan::REPOSITORY.into(),
        platforms: platforms.clone(),
    };
    record.proofs = vec![Proved {
        unit: crate::plan::REPOSITORY.into(),
        platform: platforms[0].clone(),
        build: 4001,
        verdict: 4002,
        main: None,
        records: BTreeMap::from([
            ("doc.builder.build.20261231-120000-ab0009".into(), 870),
            ("doc.tester.run.20261231-120000-cd0009".into(), 513),
        ]),
    }];
    Ok(kept)
}

#[tokio::test(start_paused = true)]
async fn a_repository_train_of_one_restarts_with_its_exact_mark_and_lands_once() -> Result<()> {
    let raw = repository_of_one()?.value()?;
    let mut kept = Journal::restore("demo", &raw)?;
    assert_eq!(kept.value()?, raw);
    let record = kept.attempt.clone().unwrap();
    // Its merge never was on the mirror.
    kept.remember_refs(&record);
    assert!(kept.unstage.is_empty());
    let events = record.events()?;
    let [event] = &events[..] else {
        panic!("not one event: {events:?}");
    };
    let land = &record.train.as_ref().unwrap().attempt.land;
    assert_eq!(event.about.as_ref().unwrap().issue, Some(7));
    assert!(event.body.get("train_remaining").is_none());
    assert_eq!(event.body["units"], json!([]));
    assert_eq!(
        event.body["merge"],
        json!({"previous_main":land.base,"merge_commit":land.tip,"resulting_main":land.tip})
    );
    let (memory, _) = MemoryHub::scripted();
    let hub = memory.connect("lander");
    for _ in 0..2 {
        for event in Journal::restore("demo", &raw)?.attempt.unwrap().events()? {
            state_once(&hub, event).await?;
        }
    }
    assert_eq!(memory.stored().len(), 1);

    let mark = "/attempt/train/attempt";
    for (path, value) in [
        ("/v", json!(7)),
        ("/v", json!(2)),
        ("/nonce", json!("another-attempt")),
        ("/land/mode", json!("units")),
        ("/land/repo", json!("other")),
        ("/land/tree", json!("7".repeat(40))),
        ("/land/members/0/issue", json!(99)),
        ("/land/members/0/head", json!("7".repeat(40))),
        ("/land/evidence/hub", json!([])),
    ] {
        let mut bad = raw.clone();
        *bad.pointer_mut(&format!("{mark}{path}")).unwrap() = value;
        assert!(Journal::restore("demo", &bad).is_err(), "{path}");
    }
    for (path, value) in [
        ("/attempt/train/remaining", json!(false)),
        ("/attempt/unit/unit", json!("alpha")),
        ("/train_gate/platforms", json!(["macos-arm64"])),
    ] {
        let mut bad = raw.clone();
        *bad.pointer_mut(path).unwrap() = value;
        assert!(Journal::restore("demo", &bad).is_err(), "{path}");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_set_aside_binds_the_exact_mark_of_a_repository_train_of_one() -> Result<()> {
    let (memory, _) = MemoryHub::scripted();
    let hub = memory.connect("lander");
    let mut kept = repository_of_one()?;
    let mut record = kept.attempt.take().unwrap();
    let by = "confirm-train";
    record.primary = "1".repeat(32);
    record.train.as_mut().unwrap().aside = Some(by.into());
    kept.drops.push(Dropped {
        by: by.into(),
        ask: record.ask.clone(),
        aside: Some(json!({"attempt":record.nonce,"receiver":record.primary,
            "outcome":Said::Landed.word(),"merge":record.staged.merge,
            "decision":record.decision_digest()?})),
        confirmed: Some(json!(record)),
    });
    record.validate("demo")?;
    record.verify_aside(by, &kept, &hub).await?;
    // Only a bound of the evidence differs.
    let land = &mut record.train.as_mut().unwrap().attempt.land;
    land.evidence.hub[0].after += 1;
    record.validate("demo")?;
    assert!(record.verify_aside(by, &kept, &hub).await.is_err());
    Ok(())
}

#[test]
fn a_scoped_single_restarts_only_with_the_mark_of_its_own_landing() -> Result<()> {
    let mut kept = dispatch(true)?;
    kept.train_gate = None;
    kept.train_place = false;
    kept.train.clear();
    let record = kept.attempt.as_mut().unwrap();
    record.train = None;
    let mut mark: Value = serde_json::from_str(include_str!(
        "../../../../../contracts/lander/landing-attempt.v6.examples/ok/rules.json"
    ))?;
    mark["receiver"] = json!(record.primary);
    mark["nonce"] = json!(record.nonce);
    mark["land"]["pr"] = json!(record.staged.pr);
    mark["land"]["base"] = json!(record.staged.main);
    mark["land"]["head"] = json!(record.staged.head);
    record.scoped = Some(Box::new(Attempt::of_message(&format!(
        "lander mark\n\n{mark}\n"
    ))?));
    let raw = kept.value()?;
    let restored = Journal::restore("demo", &raw)?;
    assert_eq!(restored.value()?, raw);
    let events = restored.attempt.unwrap().events()?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].about.as_ref().unwrap().issue, Some(7));
    for (path, value) in [
        ("/attempt/scoped/v", json!(1)),
        ("/attempt/scoped/nonce", json!("another-attempt")),
        ("/attempt/scoped/land/issue", json!(99)),
        ("/attempt/scoped/land/repo", json!("other")),
        ("/attempt/scoped/land/head", json!("7".repeat(40))),
    ] {
        let mut bad = raw.clone();
        *bad.pointer_mut(path).unwrap() = value;
        assert!(Journal::restore("demo", &bad).is_err(), "{path}");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_flow_set_aside_binds_the_original_waiver_on_the_replacement() -> Result<()> {
    let (memory, _) = MemoryHub::scripted();
    let hub = memory.connect("lander");
    let mut kept = from_mark(include_str!(
        "../../../../../contracts/lander/landing-attempt.v5.examples/ok/train-tested-waiver.json"
    ))?;
    let mut record = kept.attempt.take().unwrap();
    let by = "confirm-train";
    record.primary = "1".repeat(32);
    record.train.as_mut().unwrap().aside = Some(by.into());
    kept.drops.push(Dropped {
        by: by.into(),
        ask: record.ask.clone(),
        aside: Some(json!({"attempt":record.nonce,"receiver":record.primary,
            "outcome":Said::Landed.word(),"merge":record.staged.merge,
            "decision":record.decision_digest()?})),
        confirmed: Some(json!(record)),
    });
    record.validate("demo")?;
    record.verify_aside(by, &kept, &hub).await?;
    let member = &mut record.train.as_mut().unwrap().attempt.land.members[1];
    // Changing only the waiver ID leaves the public exceptions identical.
    member.judged.as_mut().unwrap()["tested_waiver"]["id"] = json!("another-waiver");
    record.validate("demo")?;
    assert!(record.verify_aside(by, &kept, &hub).await.is_err());
    Ok(())
}

#[test]
fn a_confirmed_stack_replays_without_a_shared_gate_or_new_jobs() -> Result<()> {
    let mut kept = dispatch(false)?;
    kept.train_gate = None;
    kept.train_place = false;
    kept.train.clear();
    let record = kept.attempt.as_mut().unwrap();
    let saved = record.train.as_mut().unwrap();
    saved.stack = true;
    saved.attempt.v = 2;
    saved.attempt.land.gate = None;
    saved.prefix[0].unit = Some(record.unit.clone());
    record.proofs.retain(|p| p.unit == record.unit.unit);
    let bounds = &mut saved.attempt.land.evidence.hub;
    bounds.retain(|b| !b.subject.ends_with("0001") && !b.subject.ends_with("0002"));
    let mut raw = kept.value()?;
    let recovered = Journal::restore("demo", &raw)?.attempt.unwrap();
    assert_eq!(recovered.stack_prefix()[0].pr, 12);
    // Old dispatches cannot identify any individual merge.
    kept.remember_refs(&recovered);
    assert!(kept.unstage.is_empty());
    let pairs = [(12, "1".repeat(40)), (14, "2".repeat(40))];
    let mut saved = raw.clone();
    saved["attempt"]["train"]["mirror_refs"] = json!(pairs);
    let mut restarted = Journal::restore("demo", &saved)?;
    assert!(restarted.unstage.is_empty());
    let stack = restarted.attempt.clone().unwrap();
    restarted.remember_refs(&stack);
    restarted.remember_refs(&stack);
    assert_eq!(restarted.unstage, pairs);
    saved["attempt"]["train"]["mirror_refs"][0][0] = json!(99);
    assert!(Journal::restore("demo", &saved).is_err());
    let events = recovered.events()?;
    assert_eq!(events.len(), 2);
    for event in events {
        assert_eq!(event.body["units"][0]["unit"], "bravo");
        assert_eq!(
            event.body["merge"]["resulting_main"],
            recovered.staged.merge
        );
    }
    raw["attempt"]["train"]["prefix"][0]["unit"]["unit"] = json!("alpha");
    assert!(Journal::restore("demo", &raw).is_err());
    Ok(())
}

#[test]
fn restoration_refuses_missing_or_changed_proof_even_with_the_same_tip() -> Result<()> {
    let raw = dispatch(false)?.value()?;
    Journal::restore("demo", &raw)?;
    for (path, value) in [
        ("/attempt/train/remaining", json!(false)),
        (
            "/attempt/train/prefix/0/unit",
            raw["attempt"]["unit"].clone(),
        ),
        (
            "/attempt/unit",
            raw["attempt"]["train"]["prefix"][0]["unit"].clone(),
        ),
        ("/attempt/proofs/0/build", json!(3999)),
        ("/attempt/proofs/1/verdict", json!(4010)),
        (
            "/attempt/proofs/2/records/doc.tester.run.20261222-120000-cd0003",
            json!(512),
        ),
        ("/attempt/train/attempt/land/gate/1/build", json!(4000)),
        (
            "/train_gate/members/0/targets/0/platforms",
            json!(["linux-x86_64"]),
        ),
        ("/train_gate/members/1/targets", json!([])),
        ("/train_gate/platforms", json!(["linux-x86_64"])),
    ] {
        let mut bad = raw.clone();
        *bad.pointer_mut(path).unwrap() = value;
        assert!(Journal::restore("demo", &bad).is_err(), "{path}");
    }
    let mut bad = dispatch(true)?.value()?;
    bad["attempt"].as_object_mut().unwrap().remove("train");
    assert!(Journal::restore("demo", &bad).is_err());
    Ok(())
}

#[test]
fn kit_and_unit_share_one_proof_but_only_the_unit_announces_a_deployment() -> Result<()> {
    let mut kept = dispatch(false)?;
    let record = kept.attempt.as_mut().unwrap();
    let train = record.train.as_mut().unwrap();
    let mut kit = kept.train[0].targets[0].clone();
    kit.unit = "kit".into();
    kept.train[0].targets = vec![kit.clone(), record.unit.clone()];
    let gate = kept.train_gate.as_mut().unwrap();
    gate.members = kept.train.clone();
    train.prefix[0].unit = Some(kit.clone());
    for pass in &mut train.attempt.land.gate.as_mut().unwrap()[..2] {
        pass.unit = "kit".into();
    }
    for proof in &mut record.proofs[..2] {
        proof.unit = "kit".into();
    }
    assert_eq!(gate.targets()?, [kit, record.unit.clone()]);
    let original = gate.request()?;
    let restored = Journal::restore("demo", &kept.value()?)?;
    let events = restored.attempt.unwrap().events()?;
    assert_eq!(events[0].body["units"], json!([]));
    assert_eq!(events[1].body["units"][0]["unit"], "bravo");
    let mut gate = restored.train_gate.unwrap();
    gate.members[1].targets[0]
        .platforms
        .push("macos-arm64".into());
    assert_ne!(gate.request()?, original);
    assert!(gate.targets().is_err());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_job_belongs_to_its_pair_even_when_two_units_have_the_same_platform() -> Result<()> {
    let mut kept = dispatch(false)?;
    let gate = kept.train_gate.as_ref().unwrap();
    let mut ask = kept.attempt.as_ref().unwrap().ask.clone();
    ask.request = gate.request()?;
    ask.head = gate.tip().merge.clone();
    let mut staged = gate.tip().clone();
    staged.main = gate.members[0].staged.main.clone();
    staged.head = ask.head.clone();
    let (memory, _) = MemoryHub::scripted();
    let hub = memory.connect("lander");
    let request = |asked| crate::plan::Gate {
        ask: &ask,
        life: None,
        staged: &staged,
        unit: "bravo",
        test_recipe: 1,
        change: None,
        originals: &[],
        after: gate.after(),
        visit: None,
        moved: None,
        asked,
        past: None,
        recorded: None,
    };
    let empty = crate::plan::Asked::new();
    let platform = "linux-x86_64";
    let crate::plan::State::Open(first) = request(&empty).state(&hub, platform).await? else {
        panic!("missing first request");
    };
    let id = first.id.unwrap();
    let job = TrainJob {
        unit: Some("bravo".into()),
        build: first.body["id"].as_str().unwrap().to_string(),
        platform: platform.into(),
        until: Time::UNIX_EPOCH,
    };
    let tip = &gate.tip().merge;
    let base = &gate.members[0].staged.main;
    let mut doc = json!({"asked":{"request":{
        "env":{"kind":"req.builder.run","sender":"lander","id":id},
        "body":first.body
    }}});
    let owns =
        |b: &Value| crate::plan::owns_gate(b, "demo", tip, base, job.target(), &job.build, &id);
    assert!(owns(&doc));
    doc["asked"]["request"]["body"]["unit"] = json!("alpha");
    assert!(!owns(&doc));
    let mut asked = crate::plan::Asked::new();
    asked.insert(
        id.clone(),
        (
            ask.request.clone(),
            crate::plan::Told::Late {
                again: Time::UNIX_EPOCH,
            },
        ),
    );
    let crate::plan::State::Open(retry) = request(&asked).state(&hub, platform).await? else {
        panic!("missing retry");
    };
    let second = retry.id.unwrap();
    assert_ne!(id, second);
    kept.train_jobs.insert(
        second.clone(),
        TrainJob {
            build: retry.body["id"].as_str().unwrap().to_string(),
            ..job.clone()
        },
    );
    kept.train_jobs.insert(id.clone(), job);
    let mut raw = kept.value()?;
    assert_eq!(Journal::restore("demo", &raw)?.train_jobs, kept.train_jobs);
    raw["train_jobs"][&id]["unit"] = json!("alpha");
    assert!(Journal::restore("demo", &raw).is_err());
    assert!(repair_ownership(&raw).is_err());
    raw.as_object_mut().unwrap().remove("train_jobs");
    assert_eq!(repair_ownership(&raw)?.1, kept.train_jobs);
    for key in [&id, &second] {
        let mut damaged = raw.clone();
        damaged["train_sent"]["train_jobs"][key]["unit"] = json!("alpha");
        assert!(repair_ownership(&damaged).is_err(), "swapped {key}");
    }
    let mut gap = raw.clone();
    gap["train_sent"]["train_jobs"]
        .as_object_mut()
        .unwrap()
        .remove(&id);
    assert!(repair_ownership(&gap).is_err());
    let mut split = kept.value()?;
    split["train_sent"]["train_jobs"]
        .as_object_mut()
        .unwrap()
        .remove(&id);
    split["train_jobs"].as_object_mut().unwrap().remove(&second);
    assert_eq!(repair_ownership(&split)?.1, kept.train_jobs);
    raw["train_sent"]["train_jobs"][&id]["platform"] = json!("macos-arm64");
    assert!(repair_ownership(&raw).is_err());
    Ok(())
}

#[test]
fn repository_requests_and_pre_upgrade_jobs_keep_their_identity() -> Result<()> {
    let mut gate = dispatch(true)?.train_gate.unwrap();
    gate.members[0].targets.clear();
    gate.platforms = vec!["linux-x86_64".into()];
    let old = "train-32acaa6e21094daf96621a50aaebcac468947a2471d9096270992c2cbc316393";
    assert_eq!(gate.request()?, old);
    let tag = crate::plan::request_tag(old, gate.after(), None);
    let id = format!("gate-{tag}-ab0001000000000000000000");
    let raw = json!({"train_gate":gate,"train_jobs":{(id.clone()):{
        "build":"20261222-120000-ab0001","platform":"linux-x86_64","until":Time::UNIX_EPOCH
    }}});
    let (restored, jobs) = ownership(&raw)?;
    assert_eq!(restored.unwrap(), gate);
    assert_eq!(jobs[&id].target(), ("repository", "linux-x86_64"));
    assert_eq!(json!(jobs), raw["train_jobs"]);
    Ok(())
}

/// The wide gate of the first member also proves the unit of the second.
#[test]
fn each_member_takes_its_own_share_of_one_proof_and_the_mark_takes_it_all() -> Result<()> {
    let mut gate = dispatch(false)?.train_gate.unwrap();
    let both = ["linux-x86_64", "macos-arm64"].map(String::from);
    let unit = |unit: &str, platforms: &[String]| GateUnit {
        unit: unit.into(),
        platforms: platforms.to_vec(),
    };
    let (alpha, bravo) = (unit("alpha", &both), unit("bravo", &both[..1]));
    let wide = vec![unit(crate::plan::KIT, &both), alpha.clone(), bravo.clone()];
    gate.members[0].targets.clone_from(&wide);
    gate.members[1].targets = vec![bravo.clone()];
    let passes: Vec<_> = (1..=5)
        .map(|n| DispatchPass {
            build: 100 + n,
            verdict: 200 + n,
            records: BTreeMap::from([(format!("doc.builder.build.{n}"), Revision(n))]),
            ..Default::default()
        })
        .collect();
    let mut work = TrainWork {
        gate,
        passes,
        stack: None,
    };
    let [first, second] = [0, 1].map(|i| work.gate.members[i].staged.clone());
    assert_eq!(work.of(&first)?, (wide, work.passes.clone()));
    assert_eq!(
        work.of(&second)?,
        (vec![bravo], vec![work.passes[4].clone()])
    );
    let proofs = work.proofs()?;
    let rows: Vec<_> = units::mark_rows(&proofs)
        .into_iter()
        .map(|p| (p.unit, p.platform, p.build, p.verdict))
        .collect();
    let row = |unit: &str, on: usize, n: u64| (unit.to_owned(), both[on].clone(), 100 + n, 200 + n);
    let expected = [
        row("kit", 0, 1),
        row("kit", 1, 2),
        row("alpha", 0, 3),
        row("alpha", 1, 4),
        row("bravo", 0, 5),
    ];
    assert_eq!(rows, expected);
    assert_eq!(
        proofs[4].records,
        BTreeMap::from([("doc.builder.build.5".into(), 5)])
    );

    assert_eq!(work.scope(), Some(attempt::Mode::Units));
    work.passes[0].kept = true;
    assert_eq!(work.scope(), Some(attempt::Mode::Units));
    let targets = std::mem::take(&mut work.gate.members[0].targets);
    work.gate.platforms = both.to_vec();
    assert_eq!(work.scope(), None);
    work.passes[0].kept = false;
    assert_eq!(work.scope(), Some(attempt::Mode::Repository));
    work.stack = Some(vec![
        (first.pr, first.merge.clone()),
        (second.pr, second.merge.clone()),
    ]);
    assert_eq!(work.scope(), None);
    work.stack = None;
    assert_eq!(attempt::Mode::Repository.version(2), 7);
    let last = work.gate.members.pop().unwrap();
    assert_eq!(work.scope(), Some(attempt::Mode::Repository));
    assert_eq!(attempt::Mode::Repository.version(1), 9);
    assert_eq!(attempt::Mode::Units.version(1), 7);
    work.passes[0].kept = true;
    assert_eq!(work.scope(), None);
    work.passes[0].kept = false;
    work.gate.members.push(last);
    work.gate.platforms.clear();
    work.gate.members[0].targets = targets;

    let mut other = second.clone();
    other.merge = "7".repeat(40);
    assert!(work.of(&other).is_err());
    work.passes.pop();
    assert!(work.of(&second).is_err());
    assert!(work.proofs().is_err());
    Ok(())
}

#[test]
fn each_refusal_of_a_single_member_counts_as_one_across_replay() -> Result<()> {
    let enqueue = |kept: &mut Kept, pr: u64| -> Result<()> {
        let mut req: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/lander/req.lander.land.v1.examples/ok/coordinator-task.json"
        ))?;
        req["env"]["id"] = json!(format!("ask-{pr}"));
        req["env"]["about"]["pr"] = json!(pr);
        req["env"]["about"]["head"] = json!(format!("{pr:040x}"));
        let msg = Message::decode(&serde_json::to_vec(&req)?, Place::new("REQ", pr))
            .map_err(anyhow::Error::msg)?;
        kept.queue.apply(&msg, Time::UNIX_EPOCH)?;
        Ok(())
    };
    for replay in [false, true] {
        let mut kept = dispatch(true)?;
        kept.queue
            .settle(&kept.attempt.take().unwrap().ask, false)?;
        let mut gate = kept.train_gate.take().unwrap();
        gate.members[0].targets[0].platforms = vec!["linux-x86_64".into()];
        enqueue(&mut kept, 13)?;
        enqueue(&mut kept, 14)?;
        for (index, expected) in [(0, (0, false)), (1, (1, false)), (2, (2, false))] {
            let ask = kept.queue.asks()[0].clone();
            let member = &mut gate.members[0];
            member.request = ask.request.clone();
            member.staged.pr = ask.pr;
            member.staged.head = ask.head.clone();
            member.staged.merge = format!("{:040x}", ask.pr + 100);
            kept.train = gate.members.clone();
            if index == 1 {
                // A real arrival gets a free gate too, and the count stays.
                let mut joined = kept.clone();
                enqueue(&mut joined, 15)?;
                let mut fresh = gate.clone();
                fresh.members[0].request = "ask-15".into();
                joined.replace_gate(Some(fresh));
                assert_eq!(joined.spent(), (1, false));
                // Dropping the waiting member also frees the next gate.
                let mut dropped = kept.clone();
                dropped.queue.refuse(&kept.queue.asks()[1])?;
                dropped.replace_gate(Some(gate.clone()));
                assert_eq!(dropped.spent(), (1, false));
            }
            kept.replace_gate(Some(gate.clone()));
            assert_eq!(kept.spent(), expected);
            let mut owner = ask.clone();
            owner.request = gate.request()?;
            owner.head = gate.tip().merge.clone();
            let draft = crate::plan::builder_request(
                &owner,
                (gate.after(), None),
                &gate.tip().main,
                "alpha",
                "linux-x86_64",
                "",
                true,
            )?;
            let cost = Cost::of(&kept.train_jobs, &kept.train_answers, expected.1);
            let more = cost.more(std::slice::from_ref(&draft));
            assert_eq!((more, gate.unprobed(expected.1)), (0, 1));
            if index == 2 {
                assert_eq!(ask.pr, 14);
                assert!(kept.train_jobs.is_empty());
                let mut moved = gate.clone();
                moved.members[0].staged.main = "7".repeat(40);
                kept.replace_gate(Some(moved));
                assert_eq!(kept.spent(), (0, false));
                continue;
            }
            let id = draft.id.unwrap();
            kept.train_jobs.insert(
                id.clone(),
                TrainJob {
                    unit: Some("alpha".into()),
                    platform: "linux-x86_64".into(),
                    build: draft.body["id"].as_str().unwrap().into(),
                    until: Time::UNIX_EPOCH,
                },
            );
            kept.train_answers
                .insert(id, (owner.request, Told::Accepted));
            if replay {
                kept = Journal::restore("demo", &kept.value()?)?;
            }
            kept.refusal = Some(Refusal {
                ask: ask.clone(),
                body: json!({"failure":"build_failed"}),
                aside: None,
            });
            kept.narrow(&gate, gate.clone());
            if replay {
                kept = Journal::restore("demo", &kept.value()?)?;
            }
            kept.queue.refuse(&ask)?;
            kept.refusal = None;
            if replay {
                kept = Journal::restore("demo", &kept.value()?)?;
            }
        }
    }
    Ok(())
}

/// `train_red` outlives a restart and each gate on its `main`, and ends with that.
#[test]
fn what_a_red_train_cost_is_kept_until_main_moves() -> Result<()> {
    let mut kept = dispatch(false)?;
    let gate = kept.train_gate.clone().context("no gate")?;
    let again = Time::UNIX_EPOCH;
    let ask = |kept: &mut Kept, n: u32, unit: &str, told: Option<Told>| {
        let job = TrainJob {
            unit: Some(unit.into()),
            build: format!("20261218-010000-{n:06x}"),
            platform: "linux-x86_64".into(),
            until: again,
        };
        kept.train_jobs.insert(format!("gate-{n}"), job);
        if let Some(told) = told {
            let answer = ("ask-12".to_owned(), told);
            kept.train_answers.insert(format!("gate-{n}"), answer);
        }
    };
    let refused = || Told::Refused {
        why: "full".into(),
        again,
    };
    let red = |kept: &Kept| kept.train_red.as_ref().map(|red| (red.builds, red.charged));

    // The first of each pair costs nothing, nor does one that no builder took.
    ask(&mut kept, 1, "alpha", Some(Told::Late { again }));
    ask(&mut kept, 2, "alpha", Some(Told::Accepted));
    ask(&mut kept, 3, "bravo", None);
    kept.replace_gate(Some(gate.clone()));
    assert_eq!(red(&kept), None);
    assert!(kept.train_jobs.is_empty() && kept.train_answers.is_empty());

    // A repeat counts before anything failed, and the same members again are extra.
    ask(&mut kept, 1, "alpha", Some(Told::Accepted));
    ask(&mut kept, 2, "alpha", None);
    ask(&mut kept, 3, "bravo", Some(refused()));
    ask(&mut kept, 4, "bravo", Some(Told::Accepted));
    kept.replace_gate(Some(gate.clone()));
    assert_eq!(red(&kept), Some((1, true)));
    ask(&mut kept, 1, "alpha", Some(Told::Accepted));
    ask(&mut kept, 2, "bravo", None);
    ask(&mut kept, 3, "bravo", Some(refused()));
    // Between two gates there is none.
    kept.replace_gate(None);
    assert_eq!(red(&kept).map(|red| red.0), Some(3));
    let saved = json!({"train_red":kept.train_red});
    assert_eq!(part::<Red>(&saved, "train_red")?, kept.train_red);

    // One that a refusal or a person left is not extra. A member that waits beside the gate, as
    // it conflicts with what is left, has not left the train.
    let mut left = gate.clone();
    let gone = left.members.pop().context("no member")?.request;
    let asks = |kept: &Kept| kept.queue.asks().to_vec();
    let (waits, others): (Vec<_>, Vec<_>) =
        asks(&kept).into_iter().partition(|ask| ask.request == gone);
    assert_eq!((waits.len(), others.len()), (1, 1));
    let mut dropped = kept.clone();
    dropped.queue.settle(&waits[0], true)?;
    for (from, charged) in [(&dropped, false), (&kept, true)] {
        let mut kept = from.clone();
        kept.replace_gate(Some(left.clone()));
        assert_eq!(red(&kept), Some((3, charged)));
        // The one that waited comes in again by itself, and any other joins.
        let own = kept.queue.asks().len() == 2;
        kept.replace_gate(Some(gate.clone()));
        assert_eq!(red(&kept), Some((3, own)));
    }

    // A search that an earlier lander saved has no count, and all of its builds are extra.
    let mut old = dispatch(false)?;
    let search = old.train_gate.as_mut().context("no gate")?;
    search.search = Some(Search {
        good: 0,
        bad: 2,
        failure: serde_json::from_value(json!({
            "unit":"alpha", "platform":"linux-x86_64", "request":"gate-0",
            "build":"20261218-010000-000000", "build_revision":3, "run":null
        }))?,
        siblings: vec![],
        passed: BTreeMap::new(),
    });
    assert_eq!(old.spent(), (0, true));
    ask(&mut old, 1, "alpha", Some(Told::Accepted));
    old.replace_gate(Some(gate.clone()));
    assert_eq!(red(&old).map(|red| red.0), Some(1));

    let mut moved = gate;
    moved.members[0].staged.main = "7".repeat(40);
    kept.replace_gate(Some(moved));
    assert_eq!(red(&kept), None);
    Ok(())
}

/// hgl-ai#7960: 14 changes with 43 builds were left, and the figure is 24. Their first gate is
/// free, also where it is formed again before anything of it was sent. Then it is a repeat.
#[test]
fn the_first_gate_of_what_a_search_left_is_no_extra_work() -> Result<()> {
    let mut kept = dispatch(false)?;
    let gate = kept.train_gate.clone().context("no gate")?;
    let back = kept.queue.asks().last().context("no ask")?.clone();
    let mut probe = gate.clone();
    probe.search = Some(Search {
        good: 0,
        bad: 1,
        failure: serde_json::from_value(json!({
            "unit":"alpha", "platform":"linux-x86_64", "request":"gate-0",
            "build":"20261218-010000-000000", "build_revision":3, "run":null
        }))?,
        siblings: vec![],
        passed: BTreeMap::new(),
    });
    kept.narrow(&gate, probe.clone());
    assert_eq!(kept.spent(), (0, true));
    let job = |n: usize| TrainJob {
        unit: Some(format!("unit-{n}")),
        build: format!("20261218-010000-{n:06x}"),
        platform: "linux-x86_64".into(),
        until: Time::UNIX_EPOCH,
    };
    kept.train_jobs.insert("gate-0".into(), job(0));
    kept.refusal = Some(Refusal {
        ask: back.clone(),
        body: json!({"failure":"build_failed"}),
        aside: None,
    });
    kept.narrow(&probe, gate.clone());
    kept.queue.settle(&back, true)?;
    kept.refusal = None;

    let mut rest = gate.clone();
    rest.members.pop();
    let wanted: Vec<_> = (0..43)
        .map(|n| {
            let body = json!({"unit":format!("unit-{n}"), "platform":"linux", "arch":"x86_64"});
            Draft::new("req.builder.run", body).id(format!("rest-{n}"))
        })
        .collect();
    let more = |kept: &Kept| {
        let (spent, charged) = kept.spent();
        let cost = Cost::of(&kept.train_jobs, &kept.train_answers, charged);
        (spent, cost.more(&wanted))
    };
    kept.replace_gate(Some(rest.clone()));
    assert_eq!(more(&kept), (1, 0));
    // The book still has the compile of the gate before, whose prefix was another one.
    let compile = crate::ahead::Job {
        id: "compile-0".into(),
        about: Default::default(),
        body: json!({}),
        until: Time::UNIX_EPOCH,
        sent: Time::UNIX_EPOCH,
        accepted: true,
        declined: false,
        refusal: None,
        hold: None,
        retry: None,
        retry_run: None,
        gate: None,
    };
    kept.ahead.rows = vec![crate::ahead::Position {
        member: rest.members[0].clone(),
        stack: "old".into(),
        jobs: vec![compile],
        compiled: true,
        waiting_slot: false,
    }];
    // A new compile of a lower member is work of this gate, also while the tip has none.
    let mut tall = kept.clone();
    let mut two = rest.clone();
    two.members.push(gate.members[1].clone());
    tall.train_gate = Some(two.clone());
    tall.train_red.as_mut().context("no count")?.members =
        two.members.iter().map(|m| m.request.clone()).collect();
    for mut own in [kept.clone(), tall] {
        let again = own.train_gate.clone();
        own.replace_gate(again.clone());
        assert_eq!(more(&own), (1, 43));
        // That one is charged for good, and what it did not send itself changes nothing.
        own.replace_gate(again);
        assert_eq!(more(&own), (1, 43));
    }
    // One from before the gate is not, though its members still use it.
    let mut shared = kept.clone();
    shared.train_red.as_mut().context("no count")?.older = shared.ahead.ids();
    let mut saved = json!({"train_red":shared.train_red});
    shared.train_red = Red::saved(&saved, &shared.train_jobs, &Default::default())?;
    // An earlier lander did not say which those are, and charged this gate.
    let mut earlier = shared.clone();
    let row = saved["train_red"].as_object_mut().context("no count")?;
    row.retain(|key, _| key != "repeat" && key != "older");
    row.insert("charged".into(), json!(true));
    earlier.train_red = Red::saved(&saved, &earlier.train_jobs, &earlier.ahead)?;
    for kept in [&mut shared, &mut earlier] {
        kept.replace_gate(Some(rest.clone()));
        assert_eq!(more(kept), (1, 0));
    }
    shared.ahead.rows[0].jobs[0].id = "compile-1".into();
    shared.replace_gate(Some(rest.clone()));
    assert_eq!(more(&shared), (1, 43));
    rest.members[0].staged.merge = "6".repeat(40);
    kept.train_gate = Some(rest.clone());
    rest.restart();
    kept.replace_gate(Some(rest.clone()));
    assert_eq!(more(&kept), (1, 0));
    kept.train_jobs.insert("rest-0".into(), job(0));
    rest.restart();
    // Also where there was no gate between the two.
    let mut between = kept.clone();
    between.replace_gate(None);
    for mut kept in [kept, between] {
        kept.replace_gate(Some(rest.clone()));
        assert_eq!(more(&kept), (1, 43));
    }
    Ok(())
}

/// An earlier lander charged the first gate of what a refusal left, and held it back for good.
#[test]
fn a_rest_that_an_earlier_lander_held_back_goes_on() -> Result<()> {
    let mut old = dispatch(false)?;
    let gate = old.train_gate.clone().context("no gate")?;
    old.attempt = None;
    let back = old.queue.asks().last().context("no ask")?.clone();
    old.queue.settle(&back, true)?;
    let mut rest = gate.clone();
    rest.members.pop();
    old.train.truncate(1);
    old.train_gate = Some(rest.clone());
    let mut raw = old.value()?;
    raw["train_red"] = json!({
        "main": rest.members[0].staged.main, "builds": 3, "charged": true,
        "members": [rest.members[0].request], "restack": [rest.members[0].request]
    });
    let mut kept = Journal::restore("demo", &raw)?;
    assert_eq!(kept.spent(), (3, false));
    // What this one saves as a repeat stays one.
    kept.train_red.as_mut().context("no count")?.charged = true;
    let kept = Journal::restore("demo", &kept.value()?)?;
    assert_eq!(kept.spent(), (3, true));
    Ok(())
}

/// A repeat that an earlier lander had under way is still one, and its builds stay in the count.
#[test]
fn a_repeat_that_an_earlier_lander_sent_stays_charged() -> Result<()> {
    let mut old = dispatch(false)?;
    let gate = old.train_gate.clone().context("no gate")?;
    let request = gate.request()?;
    let (tip, main) = (&gate.tip().merge, &gate.members[0].staged.main);
    let (platform, after) = ("linux-x86_64", gate.after());
    let of = (request.as_str(), tip.as_str());
    let digest = crate::plan::request_digest(of, main, "alpha", platform, "", after, None);
    let tag = crate::plan::request_tag(&request, after, None);
    let id = format!("gate-{tag}-{}", &digest[..24]);
    let job = TrainJob {
        unit: Some("alpha".into()),
        build: format!("20261218-010000-{}", &digest[..6]),
        platform: platform.into(),
        until: Time::UNIX_EPOCH,
    };
    old.train_jobs.insert(id, job);
    let members: Vec<_> = gate.members.iter().map(|m| &m.request).collect();
    let mut raw = old.value()?;
    raw["train_red"] = json!({
        "main": gate.members[0].staged.main, "builds": 3, "charged": true, "members": members
    });
    // `queue-renew` reads it from the rows that it could mend.
    let mut renewed = old.clone();
    let mut damaged = raw.clone();
    damaged["train_jobs"] = json!({});
    (renewed.train_gate, renewed.train_jobs) = repair_ownership(&damaged)?;
    renewed.train_red = Red::saved(&damaged, &renewed.train_jobs, &renewed.ahead)?;
    for mut kept in [Journal::restore("demo", &raw)?, renewed] {
        assert_eq!(kept.spent(), (3, true));
        kept.replace_gate(Some(gate.clone()));
        assert_eq!(kept.spent(), (4, true));
    }
    // Without the mark it was the first gate.
    raw["train_red"]["charged"] = json!(false);
    assert_eq!(Journal::restore("demo", &raw)?.spent(), (3, false));
    Ok(())
}

/// `land status` shows what holds the gate back, and another gate begins without it.
#[test]
fn what_holds_a_gate_back_is_saved_with_it() -> Result<()> {
    let mut kept = dispatch(false)?;
    kept.train_held = Some(Held::new(24, 1, 24));
    let raw = kept.value()?;
    assert_eq!(
        raw["train_held"],
        json!({"spent":24, "next":1, "figure":24,
            "command":"hgl-ai rules set lander.figures.red_builds 25 --reason TEXT"})
    );
    let mut damaged = raw.clone();
    damaged["train_held"] = json!(1);
    assert_eq!(part::<Held>(&raw, "train_held")?, kept.train_held.clone());
    assert!(part::<Held>(&damaged, "train_held").is_err());
    kept.replace_gate(kept.train_gate.clone());
    assert_eq!(kept.train_held, None);
    assert!(kept.value()?["train_held"].is_null());
    Ok(())
}

/// What is to be sent is weighed before it leaves, and what is saved already is not again.
#[test]
fn the_cost_of_a_request_is_known_before_it_is_sent() -> Result<()> {
    let of = |unit: &str, id: &str| {
        let body = json!({"unit":unit, "platform":"linux", "arch":"x86_64"});
        Draft::new("req.builder.run", body).id(id)
    };
    let job = TrainJob {
        unit: Some("alpha".into()),
        build: "20261218-010000-000001".into(),
        platform: "linux-x86_64".into(),
        until: Time::UNIX_EPOCH,
    };
    let jobs = TrainJobs::from([("gate-1".to_owned(), job)]);
    let asked = [
        of("alpha", "gate-1"),
        of("alpha", "gate-2"),
        of("bravo", "gate-3"),
    ];
    for (charged, extra, more) in [(false, 0, 1), (true, 1, 2)] {
        let cost = Cost::of(&jobs, &crate::plan::Asked::new(), charged);
        assert_eq!(
            (cost.extra(), cost.more(&asked)),
            (extra, more),
            "{charged}"
        );
    }
    Ok(())
}

/// A holder that lost its lease comes late with an earlier decision. Read with that place, the
/// Ready between the two would count once more.
#[tokio::test]
async fn an_earlier_decision_does_not_replace_a_later_one() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let hub = hub.connect("lander");
    let made = |days| Time::UNIX_EPOCH + chrono::Duration::days(days);
    let aside = |through: u64, days| SetAside {
        key: "doc.lander.aside.demo.12.0".into(),
        row: json!({"visit":"visit-12", "through":through, "made":made(days)}),
    };
    // One of an earlier lander names no place.
    let mut unplaced = aside(0, 0);
    unplaced.row = json!({"visit":"visit-12"});
    // `through` in an EVT that was made later says nothing about an earlier one.
    for (write, kept) in [
        (unplaced.clone(), unplaced.clone()),
        (aside(40, 1), aside(40, 1)),
        (aside(60, 1), aside(60, 1)),
        (aside(40, 1), aside(60, 1)),
        (unplaced, aside(60, 1)),
        (aside(3, 2), aside(3, 2)),
        (aside(70, 1), aside(3, 2)),
    ] {
        write.write(&hub).await?;
        let doc = hub.doc_get(&write.key).await?.context("no row")?;
        assert_eq!(doc.value, kept.row);
    }
    Ok(())
}

#[test]
fn admission_and_release_each_invalidate_the_previous_drop() -> Result<()> {
    let mut waiting = dispatch(false)?;
    let gate = waiting.train_gate.take();
    let record = waiting.attempt.take().unwrap();
    waiting.queue.settle(&record.ask, false)?;
    let item = |k: &Kept| {
        let a = &k.queue.asks()[0];
        json!({"repo":a.repo,"pr":a.pr,"head":a.head,"id":a.request,"at":a.revision})
    };
    let mut admitted = waiting.clone();
    admitted.replace_gate(gate);
    admitted.revise_members(&waiting)?;
    assert!(admitted.queue.withdraw(&item(&waiting)).is_err());
    let mut released = admitted.clone();
    released.replace_gate(None);
    released.revise_members(&admitted)?;
    assert!(released.queue.withdraw(&item(&admitted)).is_err());
    assert_eq!(
        released.queue.asks()[0].revision,
        waiting.queue.asks()[0].revision + 2
    );
    Ok(())
}

/// #7313: a restart finds the probe of a search that a member left under the smaller gate, if
/// that takes it over. Any later step has requests of its own.
#[test]
fn a_kept_probe_stays_with_the_smaller_gate_over_a_restart() -> Result<()> {
    let mut kept = dispatch(false)?;
    // Nothing is decided yet while a search runs.
    let ask = kept.attempt.take().context("no attempt")?.ask;
    kept.queue.settle(&ask, false)?;
    let mut old = kept.train_gate.clone().context("no gate")?;
    old.search = Some(Search {
        good: 0,
        bad: 2,
        failure: serde_json::from_value(json!({
            "unit":old.members[0].targets[0].unit, "platform":"linux-x86_64", "request":"gate-0",
            "build":"20261218-010000-000000", "build_revision":3, "run":null
        }))?,
        siblings: vec![],
        passed: BTreeMap::new(),
    });
    assert_eq!(old.width(), 1);
    let (request, after) = (old.request()?, old.after());
    let base = old.members[0].staged.main.clone();
    let digest = crate::plan::request_digest(
        (&request, &old.tip().merge),
        &base,
        &old.members[0].targets[0].unit,
        "linux-x86_64",
        "",
        after,
        None,
    );
    let tag = crate::plan::request_tag(&request, after, None);
    let job = TrainJob {
        unit: Some(old.members[0].targets[0].unit.clone()),
        build: format!("20261218-010000-{}", &digest[..6]),
        platform: "linux-x86_64".into(),
        until: Time::UNIX_EPOCH,
    };
    let jobs = TrainJobs::from([(format!("gate-{tag}-{}", &digest[..24]), job)]);
    old.check_jobs(&jobs)?;

    let mut next = old.clone();
    next.members.pop();
    next.restart();
    let fresh = next.clone();
    assert!(!next.take_probe(&old, &TrainJobs::new(), true)?);
    assert_eq!(next, fresh);
    assert!(next.take_probe(&old, &jobs, true)?);
    assert!(next.search.is_none() && next.keeps_work_of(Some(&old))?);
    assert!(!fresh.keeps_work_of(Some(&old))?);

    kept.train_gate = Some(old.clone());
    kept.train_jobs = jobs.clone();
    kept.carry_gate(next.clone());
    let restored = Journal::restore("demo", &kept.value()?)?;
    assert_eq!(restored.train_gate, Some(next.clone()));
    assert_eq!(restored.train_jobs, jobs);
    next.restart();
    assert_ne!(next.request()?, request);
    assert!(next.check_jobs(&jobs).is_err());

    // The search itself goes on only with all up to its red tip, on evidence that holds.
    let mut same = old.clone();
    same.restart();
    assert!(!same.take_probe(&old, &jobs, false)?);
    assert!(same.take_probe(&old, &jobs, true)?);
    assert_eq!(same.search, old.search);
    same.check_jobs(&jobs)?;
    Ok(())
}

#[test]
fn a_repository_train_using_a_single_mark_owes_no_mirror_ref() -> Result<()> {
    let mut kept = dispatch(true)?;
    let mut record = kept.attempt.take().unwrap();
    record.train = None;
    assert!(kept.train_gate.is_some());
    kept.remember_refs(&record);
    assert!(kept.unstage.is_empty());
    kept.train_gate = None;
    kept.remember_refs(&record);
    assert_eq!(
        kept.unstage.front(),
        Some(&(record.staged.pr, record.staged.merge))
    );
    Ok(())
}
