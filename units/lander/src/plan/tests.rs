use super::*;

fn paths(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| s.to_string()).collect()
}

#[test]
fn a_followed_merge_names_each_unit_that_it_touches() {
    for (touched, named) in [
        (&["units/b/x", "units/a/x/y", "docs/a"][..], &["a", "b"][..]),
        (&["docs/a", "kit/src/a.rs", "contracts/a/b"], &[]),
        (&["units/a/x", "kit/Cargo.toml"], &["a"]),
        // The kit's refresh deploys nothing.
        (&["kit/Cargo.lock", "units/a/Cargo.lock"], &[]),
        (&["kit/Cargo.lock", "units/a/Cargo.lock", "docs/a"], &[]),
        (&["kit/src/a.rs", "units/a/Cargo.lock"], &[]),
        (
            &["kit/Cargo.lock", "units/a/Cargo.lock", "units/b/x"],
            &["b"],
        ),
        (&["units/a/Cargo.lock"], &["a"]),
        // A file beside the units, and names that no unit has.
        (&["units/README.md", "units/kit/x", "units/A b/x"], &[]),
    ] {
        assert_eq!(units(&paths(touched)), paths(named), "{touched:?}");
    }
}

fn ends_ask(e: &anyhow::Error) -> bool {
    e.downcast_ref::<crate::standing::Unmet>()
        .is_some_and(|unmet| unmet.is_end())
}

#[test]
fn the_owners_rows_choose_the_gate_of_every_path() {
    let row = json!({"verdicts":["linux-x86_64"]});
    let only = json!({"repository":row});
    let units = json!({"tree":row,"cap":row});
    let every = json!({"tree":row,"repository":row});
    let some = json!({"tree":row,"repository":{"verdicts":["linux-x86_64"],
            "paths":["docs/","ci/v3-","README.md","kit/","units/tree/"]}});
    let docs = json!({"repository":{"verdicts":["linux-x86_64"],"paths":["docs/"]}});
    let unit = |rows: &Value, names: &[&str]| unit_of("demo", rows, &paths(names));
    for (rows, names, gate) in [
        (&only, &["src/a"][..], "repository"),
        // It has no units/, so none of these is another gate's.
        (
            &only,
            &["kit/a", "contracts/b", "units/README.md"],
            "repository",
        ),
        (&units, &["units/tree/a", "units/tree/src/b"], "tree"),
        (&some, &["units/tree/a"], "tree"),
        (
            &some,
            &["docs/a", "ci/v3-gate.sh", "README.md"],
            "repository",
        ),
        (&every, &["crates/a", "units/README.md"], "repository"),
        (&docs, &["docs/a"], "repository"),
    ] {
        assert_eq!(unit(rows, names).unwrap(), gate, "{names:?}");
    }
    for (rows, names, why) in [
        (
            &units,
            &["units/tree/a", "units/cap/b"][..],
            "crosses units",
        ),
        (&some, &["units/tree/a", "docs/b"], "crosses units"),
        (
            &units,
            &["units/tree/a", "contracts/b"],
            "no gate yet for contracts/",
        ),
        (&every, &["contracts/b"], "no gate yet for contracts/"),
        // Whatever the row lists.
        (&some, &["kit/src/lib.rs"], "no gate yet for kit/"),
        (&some, &["crates/gh/a"], "no gate covers crates/gh/a"),
        (
            &some,
            &["docs/a", "ci/main.sh"],
            "no gate covers ci/main.sh",
        ),
        (
            &units,
            &["units/README.md"],
            "no gate covers units/README.md",
        ),
        (&docs, &["src/a"], "no gate covers src/a"),
        (&every, &["units/repository/a"], "reserved name"),
        (&every, &["units/kit/a"], "reserved name"),
    ] {
        let e = unit(rows, names).unwrap_err();
        assert!(e.to_string().contains(why), "{names:?}: {e}");
        assert!(ends_ask(&e), "{names:?}");
    }
    let e = unit(&units, &[]).unwrap_err();
    assert!(e.to_string().contains("touches no path"), "{e}");
    // Whether it has a gate is for its list to say (`required::packs_nothing`).
    assert_eq!(unit(&units, &["units/release/a"]).unwrap(), RELEASE);
    // The owner can still set them, so the ask waits.
    for none in [Value::Null, json!({})] {
        let e = unit(&none, &["src/a"]).unwrap_err();
        assert!(e.to_string().contains("set github.gate.demo.units."), "{e}");
        assert!(!ends_ask(&e));
    }
}

#[test]
fn the_kit_and_the_contracts_have_a_gate_only_by_a_row_of_their_own() {
    let row = json!({"verdicts":["linux-x86_64"]});
    let rows = json!({"tree":row,"cap":row,"kit":row,"contracts":row,"repository":row});
    let unit = |names: &[&str]| unit_of("demo", &rows, &paths(names));
    for (names, target) in [
        (&["kit/src/a"][..], "kit"),
        (&["kit/Cargo.toml", "kit/src/a"], "kit"),
        (&["kit/Cargo.lock", "units/tree/Cargo.lock"], "kit"),
        (
            &[
                "kit/Cargo.toml",
                "units/cap/Cargo.lock",
                "units/tree/Cargo.lock",
            ],
            "kit",
        ),
        (&["contracts/a/b.json"], "contracts"),
        // Without the kit it is that unit's own change.
        (&["units/tree/Cargo.lock"], "tree"),
    ] {
        assert_eq!(unit(names).unwrap(), target, "{names:?}");
    }
    for names in [
        &["kit/src/a", "units/tree/Cargo.lock"][..],
        &["kit/Cargo.toml", "kit/src/a", "units/tree/Cargo.lock"],
        &["kit/Cargo.toml", "units/tree/Cargo.toml"],
        &["kit/Cargo.toml", "units/tree/sub/Cargo.lock"],
        &["units/cap/Cargo.lock", "units/tree/Cargo.lock"],
        &["kit/src/a", "contracts/a"],
        &["contracts/a", "units/tree/src/a"],
        &["contracts/a", "docs/a"],
    ] {
        let e = unit(names).unwrap_err();
        assert!(e.to_string().contains("crosses units"), "{names:?}: {e}");
        assert!(ends_ask(&e), "{names:?}");
    }
    let e = unit(&["kit/Cargo.lock", "units/kit/Cargo.lock"]).unwrap_err();
    assert!(e.to_string().contains("reserved name"), "{e}");
    assert_eq!(
        scope(KIT, &rows),
        ["kit/", "units/cap/Cargo.lock", "units/tree/Cargo.lock"]
    );
    assert_eq!(scope(CONTRACTS, &rows), ["contracts/"]);
    assert_eq!(scope("tree", &rows), ["units/tree/"]);
    assert_eq!(scope(REPOSITORY, &rows), [crate::tier::WHOLE]);
}

#[test]
fn the_kit_and_the_contracts_are_tested_by_the_plan_of_main() {
    let staged = Staged {
        pr: 34,
        main: "b".repeat(40),
        head: "a".repeat(40),
        tree: "c".repeat(40),
        merge: "d".repeat(40),
    };
    for (unit, at, path) in [
        (
            "kit",
            &staged.main,
            "units/builder/plans/demo/kit/tests.toml",
        ),
        (
            "contracts",
            &staged.main,
            "units/builder/plans/demo/contracts/tests.toml",
        ),
        ("tree", &staged.merge, "units/tree/tests.toml"),
        ("repository", &staged.merge, "tests.toml"),
    ] {
        assert_eq!(tests_file("demo", unit, &staged), format!("{at}:{path}"));
    }
}

/// The row that hgl-ai#3591 proposes to the owner for hgl-ai (units/README.md).
/// `.cargo/` and `clippy.toml` reach the build of every unit, and the gate
/// `repository` builds none. It cannot run the proof of `ci/v3-*` either.
#[test]
fn the_row_proposed_for_hgl_ai_refuses_what_reaches_every_unit() {
    let rows = json!({"lander":{"verdicts":["linux-x86_64"]},
            "repository":{"verdicts":["linux-x86_64"],"paths":["integration/",
                "design/","docs/","units/README.md","README.md","AGENTS.md"]}});
    let unit = |names: &[&str]| unit_of("hgl-ai", &rows, &paths(names));
    let covered = [
        "integration/landing/run.sh",
        "design/v3/README.md",
        "docs/build.md",
        "units/README.md",
        "README.md",
        "AGENTS.md",
        // An entry is a prefix, also one that names a file.
        "README.md.old",
    ];
    assert_eq!(unit(&covered).unwrap(), REPOSITORY);
    for path in [
        ".cargo/config.toml",
        "clippy.toml",
        "crates/gh/src/lib.rs",
        "recipes/hgl-ai.toml",
        "packaging/memcap",
        "Cargo.toml",
        "Cargo.lock",
        "ci/release-plan.sh",
        "ci/v3-gate.sh",
        "recipe.toml",
        "tests.toml",
        "docs.md",
        "crates/README.md",
    ] {
        // Alone, and beside a path that the row covers.
        for names in [&[path][..], &["docs/build.md", path]] {
            let e = unit(names).unwrap_err();
            assert_eq!(e.to_string(), format!("no gate covers {path}"));
            assert!(ends_ask(&e), "{names:?}");
        }
    }
}

#[test]
fn an_empty_prefix_covers_nothing() {
    let rows = json!({"tree":{"verdicts":["linux-x86_64"]},
            "repository":{"verdicts":["linux-x86_64"],"paths":[""]}});
    let e = unit_of("demo", &rows, &paths(&["crates/a"])).unwrap_err();
    assert!(e.to_string().contains("no gate covers crates/a"), "{e}");
}

#[test]
fn a_request_is_the_same_after_a_restart_and_new_for_other_work() -> Result<()> {
    let ask = LandAsk {
        repo: "demo".into(),
        pr: 34,
        issue: Some(12),
        head: "a".repeat(40),
        asked_at: Time::UNIX_EPOCH,
        request: "land-1".into(),
        revision: 1,
        under_way: false,
    };
    let staged = |main: &str| Staged {
        pr: 34,
        main: main.repeat(40),
        head: ask.head.clone(),
        tree: "c".repeat(40),
        merge: "d".repeat(40),
    };
    let gate_in = |visit: u64, main: &str, platform: &str, after: &str| {
        Gate {
            ask: &ask,
            life: None,
            staged: &staged(main),
            unit: "tree",
            test_recipe: 1,
            change: None,
            originals: &[],
            after: visit,
            visit: None,
            moved: None,
            asked: &Asked::new(),
            past: None,
            recorded: None,
        }
        .request(&staged(main).main, platform, after, false)
        .unwrap()
    };
    let gate = |main: &str, platform: &str, after: &str| gate_in(3, main, platform, after);
    let first = gate("b", "macos-arm64", "");
    assert!(crate::schema::accepts("req.builder.run.v2", &first.body));
    assert_eq!(first.body["arch"], "aarch64");
    // No path leaves out a step of a unit.
    assert_eq!(first.body["full"], true);
    assert_eq!(first.about.as_ref().unwrap().issue, Some(12));
    let again = gate("b", "macos-arm64", "");
    assert_eq!((&again.id, &again.body), (&first.id, &first.body));
    for other in [
        gate("e", "macos-arm64", ""),
        gate("b", "linux-x86_64", ""),
        gate("b", "macos-arm64", "19700101-000000-aaaaaa"),
        gate_in(9, "b", "macos-arm64", ""),
    ] {
        assert_ne!(other.id, first.id);
        assert_ne!(other.body["id"], first.body["id"]);
    }
    Ok(())
}

#[test]
fn a_build_from_before_the_visit_is_named() -> Result<()> {
    let ask: LandAsk = serde_json::from_value(json!({"repo":"demo","pr":34,"issue":12,
            "head":"a".repeat(40),"asked_at":"20261218T000000Z","request":"land-1",
            "revision":1}))?;
    let staged = Staged {
        pr: 34,
        main: "b".repeat(40),
        head: ask.head.clone(),
        tree: "c".repeat(40),
        merge: "d".repeat(40),
    };
    let mut built = Message::decode(
        include_bytes!("../../../../contracts/builder/evt.builder.built.v2.examples/ok/gate.json"),
        hgl_ai_kit::Place::new("EVT", 7),
    )
    .map_err(anyhow::Error::msg)?;
    let platform = stated(&built.body);
    built.env.sender = "builder".into();
    built.body["repo"] = json!("demo");
    built.body["head"] = json!(ask.head);
    built.body["base_sha"] = json!(staged.main);
    built.body["unit"] = json!("tree");
    let named = |built: &Message, after: u64| {
        let originals = [built];
        let gate = Gate {
            ask: &ask,
            life: None,
            staged: &staged,
            unit: "tree",
            test_recipe: 1,
            change: None,
            originals: &originals,
            after,
            visit: None,
            moved: None,
            asked: &Asked::new(),
            past: None,
            recorded: None,
        };
        gate.earlier(&platform)
    };
    let id = built.body["id"].as_str().unwrap();
    let why = named(&built, 7).unwrap();
    assert!(why.contains(id) && why.contains("after EVT 7"), "{why}");
    assert_eq!(named(&built, 6), None);
    built.env.sender = "builder.build-a".into();
    assert_eq!(named(&built, 7).as_ref(), Some(&why));
    built.env.sender = "tester.build-a".into();
    assert_eq!(named(&built, 7), None);
    built.env.sender = "builder.build-a".into();
    built.body["base_sha"] = json!("e".repeat(40));
    assert_eq!(named(&built, 7), None);
    Ok(())
}

/// hgl-ai#3325: the hub keeps the first answer to an id for a day.
#[tokio::test]
async fn a_request_that_the_builder_did_not_take_is_sent_under_another_id() -> Result<()> {
    use futures::StreamExt;
    use hgl_ai_kit::{Answer, Reply, State as Said};

    let (memory, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    memory.unit("builder", "builder", true);
    memory.only("req.builder.run", &["lander"]);
    let hub = memory.connect("lander");
    let ask: LandAsk = serde_json::from_value(json!({"repo":"demo","pr":34,"issue":12,
            "head":"a".repeat(40),"asked_at":"20261218T000000Z","request":"land-1",
            "revision":1}))?;
    let staged = Staged {
        pr: 34,
        main: "b".repeat(40),
        head: ask.head.clone(),
        tree: "c".repeat(40),
        merge: "d".repeat(40),
    };
    let state = async |asked: &Asked| {
        let gate = Gate {
            ask: &ask,
            life: None,
            staged: &staged,
            unit: "tree",
            test_recipe: 1,
            change: None,
            originals: &[],
            after: 0,
            visit: None,
            moved: None,
            asked,
            past: None,
            recorded: None,
        };
        gate.state(&hub, "linux-x86_64").await
    };
    let mut asked = Asked::new();
    // However often it is late. One refusal is not the last word.
    for late in [true, false, true, false] {
        let again = hub.clock().now() + chrono::Duration::seconds(30);
        let why = "hub unreachable".to_owned();
        let told = match late {
            true => Told::Late { again },
            false => Told::Refused { why, again },
        };
        let State::Open(request) = state(&asked).await? else {
            panic!("no request after {asked:?}");
        };
        let id = request.id.clone().unwrap();
        assert_eq!(asked.insert(id, ("land-1".into(), told)), None);
        if asked.len() < 4 {
            clock.advance(chrono::Duration::seconds(29));
            assert!(matches!(state(&asked).await?, State::Held(_)));
            clock.advance(chrono::Duration::seconds(1));
        }
    }
    let e = state(&asked).await.err().unwrap();
    assert!(e.to_string().contains("not run: hub unreachable"), "{e}");
    assert!(ends_ask(&e));
    let State::Open(request) = state(&Asked::new()).await? else {
        panic!("no request");
    };
    let id = request.id.clone().unwrap();
    let taken = Asked::from([(id, ("land-1".into(), Told::Accepted))]);
    let State::Building(id) = state(&taken).await? else {
        panic!("not under way");
    };
    assert_eq!(request.body["id"], json!(id));

    let (env, body) = (*request).clone().stamp("lander", hub.clock().as_ref());
    let mut row = body.clone();
    row["asked"] = json!({"request":{"env":env,"body":body}});
    row["host"] = json!("build-a");
    row["status"] = json!("queued");
    let key = format!("{BUILD}.{id}");
    let revision = memory
        .connect("builder.build-a")
        .doc_create(&key, row.clone())
        .await?;
    row["host"] = json!("build-b");
    row["moved"] = json!([{"from":"build-a","at":"20261218T000100Z"}]);
    let replacement = memory.connect("builder.build-b");
    let revision = replacement.doc_update(&key, row.clone(), revision).await?;

    // A restarted reader has no remembered acceptance to fall back on.
    let State::Unheard(recovered) = state(&Asked::new()).await? else {
        panic!("the restarted gate did not recover the accepted build");
    };
    assert_eq!(recovered.id, request.id);
    assert_eq!(recovered.body, request.body);

    let mut requests = replacement.requests("builder").await?;
    let accept = async {
        let delivery = requests.next().await.context("missing replay")??;
        let replay = delivery
            .message
            .as_ref()
            .map_err(|bad| anyhow::anyhow!("invalid replay: {}", bad.reason))?;
        assert_eq!(Some(&replay.env.id), request.id.as_ref());
        assert_eq!(replay.body, request.body);
        let mut reply = Reply::accepted();
        reply.value = Some(json!({"id":replay.body["id"]}));
        replacement
            .answer(replay, reply.body(&replay.env.id))
            .await?;
        delivery.ack().await?;
        Ok::<_, anyhow::Error>(())
    };
    let until = hub.clock().now() + chrono::Duration::seconds(30);
    let (answer, ()) = tokio::try_join!(
        async {
            hub.request(*recovered, until)
                .await
                .map_err(anyhow::Error::from)
        },
        accept
    )?;
    let Answer::Reply(reply) = answer else {
        panic!("the replacement did not answer the replay");
    };
    assert_eq!(reply.env.sender, "builder.build-b");
    let (of, reply) = Reply::of(&reply.body).context("invalid replay reply")?;
    assert_eq!(Some(of.as_str()), request.id.as_deref());
    assert_eq!(reply.state, Said::Accepted);
    assert_eq!(reply.value, Some(json!({"id":id})));
    let accepted = Asked::from([(of, (ask.request.clone(), Told::Accepted))]);
    assert!(matches!(state(&accepted).await?, State::Building(work) if work == id));

    row["status"] = json!("pass");
    replacement.doc_update(&key, row.clone(), revision).await?;
    let sent = replacement
        .publish(Draft::new("evt.builder.built", row).about(ask.about()))
        .await?;
    let built = hub
        .read_at(&sent.place)
        .await?
        .context("missing completion")?;
    let gate = Gate {
        ask: &ask,
        life: None,
        staged: &staged,
        unit: "tree",
        test_recipe: 1,
        change: None,
        originals: &[&built],
        after: 0,
        visit: None,
        moved: None,
        asked: &accepted,
        past: None,
        recorded: None,
    };
    assert!(matches!(gate.state(&hub, "linux-x86_64").await?, State::Testing(work) if work == id));

    let ids = recorded_for(&hub, &ask).await?;
    let known = (&[][..], &ids);
    let pair = ("tree", "linux-x86_64");
    assert!(started_on(&hub, known, &ask, &staged.main, pair, (0, None, None), None).await?);
    let moved_main = "e".repeat(40);
    assert!(!started_on(&hub, known, &ask, &moved_main, pair, (0, None, None), None).await?);
    let newer_head = LandAsk {
        head: "f".repeat(40),
        ..ask.clone()
    };
    assert!(
        !started_on(
            &hub,
            known,
            &newer_head,
            &staged.main,
            pair,
            (0, None, None),
            None
        )
        .await?
    );
    Ok(())
}

pub(crate) fn staged_ask() -> Result<(LandAsk, Staged)> {
    let ask: LandAsk = serde_json::from_value(json!({"repo":"demo","pr":34,"issue":12,
            "head":"a".repeat(40),"asked_at":"20261218T000000Z","request":"land-1",
            "revision":1}))?;
    let staged = Staged {
        pr: 34,
        main: "b".repeat(40),
        head: ask.head.clone(),
        tree: "c".repeat(40),
        merge: "d".repeat(40),
    };
    Ok((ask, staged))
}

pub(crate) fn empty_tree_gate<'a>(
    ask: &'a LandAsk,
    staged: &'a Staged,
    asked: &'a Asked,
) -> Gate<'a> {
    Gate {
        ask,
        life: None,
        staged,
        unit: "tree",
        test_recipe: 1,
        change: None,
        originals: &[],
        after: 0,
        visit: None,
        moved: None,
        asked,
        past: None,
        recorded: None,
    }
}

#[tokio::test]
async fn a_pending_gate_gets_new_work_after_an_unannounced_return() -> Result<()> {
    let (ask, staged) = staged_ask()?;
    let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    memory.unit("builder", "builder", false);
    let (hub, builder) = (memory.connect("lander"), memory.connect("builder"));
    let platform = "linux-x86_64";
    let moved = Time::from_timestamp(5, 0).unwrap();
    let returned = Time::from_timestamp(7, 0).unwrap();
    let empty = Asked::new();
    let first = Gate {
        visit: Some("first"),
        moved: Some((moved, 0)),
        ..empty_tree_gate(&ask, &staged, &empty)
    };
    let State::Open(old) = first.state(&hub, platform).await? else {
        panic!("the first visit did not request work");
    };
    let old_id = old.body["id"].as_str().unwrap().to_owned();
    let accepted = Asked::from([(
        old.id.clone().unwrap(),
        (ask.request.clone(), Told::Accepted),
    )]);
    let (env, body) = (*old).clone().stamp("lander", hub.clock().as_ref());
    let mut record = body.clone();
    record["host"] = json!("build-a");
    record["status"] = json!("pass");
    record["asked"] = json!({"request":{"env":env,"body":body}});
    builder
        .doc_create(&format!("doc.builder.build.{old_id}"), record.clone())
        .await?;
    record["base_sha"] = json!(staged.main);
    let (env, body) = Draft::new("evt.builder.built", record)
        .v(2)
        .stamp("builder", hub.clock().as_ref());
    let built = Message {
        env,
        body,
        place: hgl_ai_kit::Place::new("EVT", 11),
    };
    let ids = BTreeSet::from([old_id.clone()]);
    let originals = [&built];
    for asked in [&accepted, &empty] {
        let gate = Gate {
            after: first.after,
            visit: Some("return"),
            moved: Some((returned, 0)),
            originals: &originals,
            recorded: Some(&ids),
            ..empty_tree_gate(&ask, &staged, asked)
        };
        let State::Open(fresh) = gate.state(&hub, platform).await? else {
            panic!("the old request held the returning visit");
        };
        assert_ne!(fresh.id, old.id);
        assert_ne!(fresh.body["id"], old_id);
        assert!(gate.earlier(platform).unwrap().contains("hub storage time"));
    }
    assert!(
        !started_on(
            &hub,
            (&originals, &ids),
            &ask,
            &staged.main,
            ("tree", platform),
            (first.after, Some((returned, 0)), Some("return")),
            None,
        )
        .await?
    );
    Ok(())
}

/// hgl-ai#5194. Without a life each ID stays as a lander before this one made it.
#[tokio::test]
async fn each_life_has_its_own_requests_and_none_answers_for_another() -> Result<()> {
    let (ask, staged) = staged_ask()?;
    let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    memory.unit("builder", "builder", false);
    let (hub, builder) = (memory.connect("lander"), memory.connect("builder"));
    let (asked, platform) = (Asked::new(), "linux-x86_64");
    let gate = |life: Option<u64>| Gate {
        life,
        ..empty_tree_gate(&ask, &staged, &asked)
    };
    let request = |life| gate(life).request(&staged.main, platform, "", false);
    let first = request(None)?;
    assert_eq!(
        first.id.as_deref(),
        Some("gate-f4efecd6a2d9caac-d797428312eadc250f30329e")
    );
    assert_eq!(first.body["id"], "20261218-000000-d79742");
    assert!(first.body.get("life").is_none());
    let (old, new) = (request(Some(42))?, request(Some(57))?);
    for (draft, life) in [(&old, 42), (&new, 57)] {
        assert!(crate::schema::accepts("req.builder.run.v2", &draft.body));
        assert_eq!(draft.body["life"], life);
    }
    let ids = [&first, &old, &new].map(|d| (d.id.clone(), d.body["id"].to_string()));
    for (a, b) in [(0, 1), (0, 2), (1, 2)] {
        assert_ne!(ids[a].0, ids[b].0);
        assert_ne!(ids[a].1, ids[b].1);
    }

    // 42 runs when 57 joins. A restarted lander finds each only under its own life.
    let (env, body) = old.clone().stamp("lander", hub.clock().as_ref());
    let id = body["id"].as_str().unwrap().to_owned();
    let mut row = body.clone();
    row["status"] = json!("running");
    row["asked"] = json!({"request":{"env":env,"body":body}});
    builder
        .doc_create(&format!("{BUILD}.{id}"), row.clone())
        .await?;
    let recorded = recorded_for(&hub, &ask).await?;
    let known = (&[][..], &recorded);
    let pair = ("tree", platform);
    for (life, runs) in [(None, false), (Some(42), true), (Some(57), false)] {
        assert_eq!(
            started_on(&hub, known, &ask, &staged.main, pair, (0, None, None), life).await?,
            runs,
            "{life:?}"
        );
        let mut gate = gate(life);
        gate.recorded = Some(&recorded);
        match gate.state(&hub, platform).await? {
            State::Unheard(again) => {
                assert!(runs, "{life:?}");
                assert_eq!((&again.id, &again.body), (&old.id, &old.body));
            }
            State::Open(_) => assert!(!runs, "{life:?}"),
            _ => panic!("{life:?}"),
        }
    }
    let mut later = gate(Some(57));
    later.recorded = Some(&recorded);
    assert!(later.begun_in_another_life(&hub, platform).await?);
    assert!(!later.begun_in_another_life(&hub, "macos-arm64").await?);
    later.after = 9;
    assert!(!later.begun_in_another_life(&hub, platform).await?);

    // The end of the older one ends no gate of the later life.
    row["reason"] = json!("removed");
    let sent = builder
        .publish(Draft::new("evt.builder.not_run", row))
        .await?;
    let event = hub.read_at(&sent.place).await?.unwrap();
    let originals = [&event];
    for (life, over) in [(Some(42), true), (Some(57), false)] {
        let mut gate = gate(life);
        gate.originals = &originals;
        let state = gate.state(&hub, platform).await;
        assert_eq!(state.is_err_and(|e| ends_ask(&e)), over, "{life:?}");
    }
    Ok(())
}

#[tokio::test]
async fn a_peer_can_report_not_run_for_an_absent_host() -> Result<()> {
    let (ask, staged) = staged_ask()?;
    for what in ["build", "tests"] {
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        for unit in ["builder", "tester"] {
            memory.unit(unit, unit, true);
        }
        let hub = memory.connect("lander");
        let asked = Asked::new();
        let mut gate = empty_tree_gate(&ask, &staged, &asked);
        let platform = "linux-x86_64";
        let mut build = gate.request(&staged.main, platform, "", false)?.body;
        let id = build["id"].as_str().unwrap().to_owned();
        build["host"] = json!("build-a");
        let builder = memory.connect("builder.build-a");
        if what == "build" {
            build["status"] = json!("not-run");
            build["reason"] = json!("host fault");
        } else {
            build["status"] = json!("pass");
        }
        builder
            .doc_create(&format!("{BUILD}.{id}"), build.clone())
            .await?;
        let mut events = Vec::new();
        let (peer, kind, row) = if what == "build" {
            ("builder.build-b", "evt.builder.not_run", build)
        } else {
            let sent = builder
                .publish(Draft::new("evt.builder.built", build))
                .await?;
            events.push(hub.read_at(&sent.place).await?.unwrap());
            let run = "20261218-000000-cccccc";
            let row = json!({"id":run,"build":id,"host":"test-a","kind":"release",
                    "asked":{"event":{"kind":"evt.builder.built","build":id}},
                    "status":"not-run","reason":"host fault"});
            memory
                .connect("tester.test-b")
                .doc_create(&format!("{RUN}.{run}"), row.clone())
                .await?;
            ("tester.test-b", "evt.tester.not_run", row)
        };
        let sent = memory.connect(peer).publish(Draft::new(kind, row)).await?;
        events.push(hub.read_at(&sent.place).await?.unwrap());
        let originals = events.iter().collect::<Vec<_>>();
        gate.originals = &originals;
        let error = gate.state(&hub, platform).await.err().unwrap();
        assert!(ends_ask(&error));
        assert!(
            error
                .to_string()
                .contains(&format!("{what} not run: host fault"))
        );
    }
    Ok(())
}

#[tokio::test]
async fn reused_work_falls_with_the_work_it_came_from() -> Result<()> {
    const ORIGIN: &str = "20261218-000000-aaaaaa";
    const PRIOR: &str = "20261218-000000-bbbbbb";
    let cases = [("", false), ("build", true), ("run", true), ("prior", true)];
    for (hosts, (gone, falls)) in [false, true]
        .into_iter()
        .flat_map(|h| cases.map(|c| (h, c)))
    {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let of = |who: &str| match (hosts, who) {
            (false, _) => who.to_owned(),
            (true, "builder") => "builder.build-a".to_owned(),
            (true, _) => format!("{who}.test-a"),
        };
        for unit in ["builder", "tester"] {
            hub.unit(unit, unit, hosts);
        }
        let (ask, staged) = staged_ask()?;
        let asked = Asked::new();
        let mut gate = empty_tree_gate(&ask, &staged, &asked);
        let State::Open(first) = gate.state(&hub.connect("lander"), "linux-x86_64").await? else {
            panic!("no request");
        };
        let id = first.body["id"].as_str().unwrap();
        let run = "20261218-000000-cccccc";
        let maker = "20261218-000000-dddddd";
        let replaced = |name: &str| {
            if gone == name {
                json!("x")
            } else {
                Value::Null
            }
        };
        for (who, kind, id, value) in [
            ("builder", "build", id, json!({"reused":{"from":ORIGIN}})),
            (
                "builder",
                "build",
                ORIGIN,
                json!({"replaced":replaced("build")}),
            ),
            (
                "builder",
                "build",
                PRIOR,
                json!({"replaced":replaced("prior")}),
            ),
            (
                "tester",
                "run",
                run,
                json!({"build":id,"reused":{"from":maker}}),
            ),
            (
                "tester",
                "run",
                maker,
                json!({"build":PRIOR,"replaced":replaced("run")}),
            ),
        ] {
            let name = format!("doc.{who}.{kind}.{id}");
            hub.connect(&of(who)).doc_create(&name, value).await?;
        }
        let event = async |who: &str, kind: &str, body| {
            let from = hub.connect(&of(who));
            let place = from.publish(Draft::new(kind, body)).await?.place;
            Ok::<_, anyhow::Error>(from.read_at(&place).await?.unwrap())
        };
        let built = json!({"id":id,"platform":"linux","arch":"x86_64","status":"pass"});
        let built = event("builder", "evt.builder.built", built).await?;
        let verdict = json!({"id":run,"build":id,"word":"pass"});
        let verdict = event("tester", "evt.tester.verdict", verdict).await?;
        let originals = [&built, &verdict];
        gate.originals = &originals;
        match gate.state(&hub.connect("lander"), "linux-x86_64").await {
            Ok(State::Open(next)) => {
                assert!(falls, "{gone}");
                assert_ne!(next.body["id"], first.body["id"]);
                assert_ne!(next.id, first.id);
            }
            Err(e) => assert!(!falls && e.to_string().contains("does not prove"), "{e}"),
            Ok(_) => panic!("{gone}: no new request"),
        }
    }
    Ok(())
}

/// hgl-ai#5194: the first request of life 57 came too late, and the builder recorded its
/// retry. A restarted lander knows neither reply, and replays the retry by its record.
#[tokio::test]
async fn a_restart_replays_the_recorded_retry_of_the_same_life() -> Result<()> {
    let (ask, staged) = staged_ask()?;
    let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    memory.unit("builder", "builder", false);
    let (hub, builder) = (memory.connect("lander"), memory.connect("builder"));
    let platform = "linux-x86_64";
    let gate = |life, asked, recorded| Gate {
        life,
        recorded,
        ..empty_tree_gate(&ask, &staged, asked)
    };
    let none = Asked::new();
    let first = gate(Some(57), &none, None).request(&staged.main, platform, "", false)?;
    let again = hub.clock().now();
    let late = (ask.request.clone(), Told::Late { again });
    let late = Asked::from([(first.id.clone().unwrap(), late)]);
    let State::Open(retry) = gate(Some(57), &late, None).state(&hub, platform).await? else {
        panic!("no retry of a late request");
    };
    assert_ne!(retry.id, first.id);
    assert_eq!(retry.body["life"], 57);
    let (env, body) = retry.clone().stamp("lander", hub.clock().as_ref());
    let mut row = body.clone();
    row["status"] = json!("running");
    row["asked"] = json!({"request":{"env":env,"body":body}});
    let key = format!("{BUILD}.{}", row["id"].as_str().unwrap());
    builder.doc_create(&key, row).await?;

    let recorded = recorded_for(&hub, &ask).await?;
    for life in [Some(57), Some(42), None] {
        match gate(life, &none, Some(&recorded))
            .state(&hub, platform)
            .await?
        {
            State::Unheard(replay) => {
                assert_eq!(life, Some(57));
                assert_eq!((&replay.id, &replay.body), (&retry.id, &retry.body));
            }
            State::Open(fresh) => {
                assert_ne!(life, Some(57));
                assert_ne!(fresh.id, retry.id);
            }
            _ => panic!("{life:?}"),
        }
    }
    Ok(())
}

#[tokio::test]
async fn legacy_retry_beyond_chain_errors_instead_of_treating_gate_fresh() -> Result<()> {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.unit("builder", "builder", false);
    let ask: LandAsk = serde_json::from_value(json!({
        "repo":"demo","pr":34,"issue":12,
        "head":"a".repeat(40),"asked_at":"20261218T000000Z","request":"land-1",
        "revision":1
    }))?;
    let main = "b".repeat(40);
    let staged = Staged {
        pr: 34,
        main: main.clone(),
        head: ask.head.clone(),
        tree: "c".repeat(40),
        merge: "d".repeat(40),
    };
    let mut after = String::new();
    let mut digest = String::new();
    for _ in 0..=LEGACY_RETRY_CHAIN {
        digest = request_digest(
            (&ask.request, &ask.head),
            &main,
            "contracts",
            "linux-x86_64",
            &after,
            0,
            None,
        );
        after = build_id_of(&ask, &digest);
    }
    let build_id = after;
    let legacy_env_id = format!("gate-{}", &digest[..24]);
    let key = format!("{BUILD}.{build_id}");
    let builder = hub.connect("builder");
    let lander = hub.connect("lander");
    let pair = ("contracts", "linux-x86_64");
    let asked = Asked::new();

    // Same-second event-triggered artifact builds in another repo do not trigger
    // legacy retry exhaustion.
    for (art_id, status) in [
        ("20261218-000000-000001", "pass"),
        ("20261218-000000-000002", "queued"),
    ] {
        let art = json!({
            "id": art_id,
            "status": status,
            "purpose": "artifact",
            "asked": {
                "event": {
                    "kind": "evt.lander.landed",
                    "id": format!("landed-{art_id}"),
                    "body": {
                        "id": art_id,
                        "repo": "other",
                        "head": "e".repeat(40),
                        "unit": "builder",
                        "purpose": "artifact",
                        "platform": "linux",
                        "arch": "x86_64"
                    }
                }
            }
        });
        builder
            .doc_create(&format!("{BUILD}.{art_id}"), art)
            .await?;
    }
    let recorded = recorded_for(&lander, &ask).await?;
    assert!(recorded.contains("20261218-000000-000001"));
    assert!(recorded.contains("20261218-000000-000002"));
    let known = (&[][..], &recorded);
    assert!(!started_on(&lander, known, &ask, &main, pair, (0, None, None), None).await?);
    let gate = Gate {
        ask: &ask,
        life: None,
        staged: &staged,
        unit: "contracts",
        test_recipe: 1,
        change: None,
        originals: &[],
        after: 0,
        visit: None,
        moved: None,
        asked: &asked,
        past: None,
        recorded: Some(&recorded),
    };
    let state = gate.state(&lander, "linux-x86_64").await?;
    assert!(matches!(state, State::Open(_)));

    let doc = |status: &str| {
        json!({
            "id": build_id,
            "status": status,
            "purpose": "gate",
            "asked": {
                "request": {
                    "env": {"id": legacy_env_id},
                    "body": {
                        "id": build_id,
                        "repo": ask.repo,
                        "head": ask.head,
                        "base": main,
                        "unit": "contracts",
                        "purpose": "gate",
                        "platform": "linux",
                        "arch": "x86_64"
                    }
                }
            }
        })
    };
    let rev = builder.doc_create(&key, doc("queued")).await?;
    let recorded = recorded_for(&lander, &ask).await?;
    assert!(recorded.contains(&build_id));

    let gate = Gate {
        ask: &ask,
        life: None,
        staged: &staged,
        unit: "contracts",
        test_recipe: 1,
        change: None,
        originals: &[],
        after: 0,
        visit: None,
        moved: None,
        asked: &asked,
        past: None,
        recorded: Some(&recorded),
    };
    let e = gate.state(&lander, "linux-x86_64").await.err().unwrap();
    assert!(e.to_string().contains("cannot verify legacy"), "{e}");
    let known = (&[][..], &recorded);
    let e = started_on(&lander, known, &ask, &main, pair, (0, None, None), None)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("cannot verify legacy"), "{e}");

    // A failed legacy build beyond the chain cutoff does not block a fresh gate.
    builder.doc_update(&key, doc("fail"), rev).await?;
    assert!(!started_on(&lander, known, &ask, &main, pair, (0, None, None), None).await?);
    let state = gate.state(&lander, "linux-x86_64").await?;
    assert!(matches!(state, State::Open(_)));
    Ok(())
}

#[test]
fn libraries_and_user_list_edits_choose_primary_and_scope() {
    let row = json!({"verdicts":["linux-x86_64"]});
    let rows = json!({
        "builder": row, "recipe": row, "capcall": row, "engine": row,
        "kit": row, "contracts": row,
        "repository": {"verdicts":["linux-x86_64"], "paths":["docs/"]}
    });
    // Plain library changes.
    for names in [
        &["libs/recipe/src/lib.rs"][..],
        &["libs/recipe/lib.toml"],
        &["libs/recipe/lib.toml", "libs/recipe/src/lib.rs"],
    ] {
        let chosen = choose("demo", &rows, &paths(names)).unwrap();
        assert_eq!(chosen.primary, "recipe", "{names:?}");
        assert!(chosen.is_library, "{names:?}");
        assert!(chosen.lib_users.is_empty(), "{names:?}");
        assert_eq!(scope_of(&chosen, &rows), ["libs/recipe/"]);
    }
    // Unit adding or removing itself in one or more provider `lib.toml` files.
    let chosen = choose(
        "demo",
        &rows,
        &paths(&["units/builder/Cargo.toml", "libs/recipe/lib.toml"]),
    )
    .unwrap();
    assert_eq!(chosen.primary, "builder");
    assert!(!chosen.is_library);
    assert_eq!(chosen.lib_users, paths(&["recipe"]));
    assert_eq!(
        scope_of(&chosen, &rows),
        ["libs/recipe/lib.toml", "units/builder/"]
    );
    // Library adding or removing itself in another library's `lib.toml`.
    let chosen = choose(
        "demo",
        &rows,
        &paths(&[
            "libs/engine/Cargo.toml",
            "libs/recipe/lib.toml",
            "libs/capcall/lib.toml",
        ]),
    )
    .unwrap();
    assert_eq!(chosen.primary, "engine");
    assert!(chosen.is_library);
    assert_eq!(chosen.lib_users, paths(&["capcall", "recipe"]));
    assert_eq!(
        scope_of(&chosen, &rows),
        [
            "libs/capcall/lib.toml",
            "libs/engine/",
            "libs/recipe/lib.toml"
        ]
    );
    // Disallowed combinations.
    for (names, why) in [
        (
            &["units/builder/Cargo.toml", "libs/recipe/src/lib.rs"][..],
            "crosses units",
        ),
        (
            &["libs/engine/Cargo.toml", "libs/recipe/src/lib.rs"],
            "crosses units",
        ),
        (
            &["libs/engine/lib.toml", "libs/recipe/lib.toml"],
            "crosses units",
        ),
        (&["kit/src/lib.rs", "libs/recipe/lib.toml"], "crosses units"),
        (
            &["contracts/a/b.json", "libs/recipe/lib.toml"],
            "crosses units",
        ),
        (&["docs/a.md", "libs/recipe/lib.toml"], "crosses units"),
        (
            &["units/recipe/Cargo.toml", "libs/recipe/lib.toml"],
            "crosses units",
        ),
        (&["libs/kit/src/lib.rs"], "reserved name"),
        (&["libs/contracts/lib.toml"], "reserved name"),
        (&["libs/repository/src/lib.rs"], "reserved name"),
        (&["libs/README.md"], "no gate covers libs/README.md"),
    ] {
        let e = choose("demo", &rows, &paths(names)).unwrap_err();
        assert!(e.to_string().contains(why), "{names:?}: {e}");
        assert!(ends_ask(&e), "{names:?}");
    }
    // `tests_file_in` and `recipe_dir_in` place libraries under `libs/<name>/`.
    let main = "a".repeat(40);
    let merge = "b".repeat(40);
    assert_eq!(
        tests_file_in("demo", "recipe", true, &main, &merge),
        format!("{merge}:libs/recipe/tests.toml")
    );
    assert_eq!(
        tests_file_in("demo", "builder", false, &main, &merge),
        format!("{merge}:units/builder/tests.toml")
    );
    assert_eq!(recipe_dir_in("demo", "recipe", OwnDir::Lib), "libs/recipe/");
    assert_eq!(
        recipe_dir_in("demo", "builder", OwnDir::Unit),
        "units/builder/"
    );
    assert_eq!(
        recipe_dir_in("demo", "recipe", OwnDir::Reviewed),
        "units/builder/plans/demo/recipe/"
    );
    // Only areas and missing units of the judge repository fall back to a reviewed plan.
    assert_eq!(own_dir("web", false, false, false), OwnDir::Unit);
    assert_eq!(
        recipe_dir_in("demo", "web", own_dir("web", false, false, false)),
        "units/web/"
    );
    assert_eq!(own_dir("web", false, false, true), OwnDir::Reviewed);
    assert_eq!(
        recipe_dir_in("demo", "web", own_dir("web", false, false, true)),
        "units/builder/plans/demo/web/"
    );
    assert_eq!(own_dir(KIT, false, false, false), OwnDir::Reviewed);
    assert_eq!(own_dir(CONTRACTS, false, false, false), OwnDir::Reviewed);
    assert_eq!(own_dir(REPOSITORY, false, false, true), OwnDir::Unit);
    assert_eq!(
        recipe_dir_in("demo", REPOSITORY, own_dir(REPOSITORY, false, false, true)),
        ""
    );
    assert_eq!(own_dir("web", true, false, true), OwnDir::Unit);
    assert_eq!(own_dir("recipe", false, true, true), OwnDir::Lib);
}
