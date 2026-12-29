//! Removal by life and request id (hgl-ai#4531), `life` in `tree list`, and `saved` in
//! `make` and `copy` (hgl-ai#4484).
use super::*;

#[test]
fn a_removal_names_the_life_that_ends_and_leaves_a_later_one() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    f.ok(&["copy"], copy("test", &f.head));
    let main = json!({"kind":"main","repo":"demo","user":build()});
    f.ok(&["make"], main);
    let legacy = f.root.join("work/worker/demo-12");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(
        legacy.join("task.json"),
        json!({"seat":"worker","repo":"demo","issue":12,"branch":"topic","base":"origin/main",
            "created_at":"20261218T171000Z","start":f.head})
        .to_string(),
    )
    .unwrap();

    let rows = f.ok(&["list"], Value::Null);
    let life_of = |rows: &Value, key: &str| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|r| r["key"] == key)
            .unwrap()
            .get("life")
            .cloned()
    };
    assert_eq!(life_of(&rows, KEY), Some(json!(0)));
    assert_eq!(life_of(&rows, &format!("{KEY}=test")), Some(json!(0)));
    assert_eq!(life_of(&rows, "host-a=demo"), None);
    assert_eq!(life_of(&rows, "host-a.worker.demo-12"), None);

    f.free(KEY, turn("impl"));
    f.free(&format!("{KEY}=test"), turn("test"));
    let gone = f.ok(&["remove", KEY, "--life", "0"], Value::Null);
    assert_eq!(gone["life"], 0);
    assert!(gone.get("id").is_none());
    assert!(gone.get("repeated").is_none());

    // Opened in life 70: a late removal of life 0 or 69 is `later-life`, whether in use or idle.
    let next = dir(&f.ok(&["make"], of(70)));
    assert_eq!(next, worker);
    let rows = f.ok(&["list"], Value::Null);
    assert_eq!(life_of(&rows, KEY), Some(json!(70)));
    for args in [
        &["remove", KEY, "--life", "0"][..],
        &["remove", KEY, "--life", "69"][..],
        &["remove", KEY, "--salvage", "--life", "69"][..],
    ] {
        f.err(args, Value::Null, "later-life");
    }
    f.free(KEY, turn("impl"));
    for args in [
        &["remove", KEY, "--life", "0"][..],
        &["remove", KEY, "--life", "69"][..],
        &["remove", KEY, "--salvage", "--life", "69"][..],
    ] {
        f.err(args, Value::Null, "later-life");
    }
    assert!(next.join("src/README").is_file());

    // A removal of a greater life removes the earlier place and marks the greater life.
    let gone = f.ok(&["remove", KEY, "--life", "80"], Value::Null);
    assert_eq!(gone["life"], 80);
    assert!(!next.exists());
    for late in [make(), of(70), of(80)] {
        f.err(&["make"], late, "removed");
    }
    assert_eq!(f.ok(&["make"], of(81))["reused"], false);
}

#[test]
fn a_removal_of_an_absent_place_ends_its_life_without_lowering_a_later_mark() {
    // Never made on this host: mark ends life 70 so a late make or copy of life 70 is refused.
    let f = Fixture::new();
    f.err(&["remove", KEY, "--life", "70"], Value::Null, "gone");
    f.err(&["make"], make(), "removed");
    f.err(&["make"], of(70), "removed");
    let mut test = copy("test", &f.head);
    test["life"] = 70.into();
    f.err(&["copy"], test, "removed");
    // A late removal of life 0 leaves the mark at 70.
    f.err(&["remove", KEY, "--life", "0"], Value::Null, "gone");
    f.err(&["make"], of(70), "removed");
    assert_eq!(f.ok(&["make"], of(71))["reused"], false);

    // Removed in life 0; life 70 never made a place here; closed in life 70.
    let f = Fixture::new();
    f.topic();
    f.free(KEY, turn("impl"));
    assert_eq!(
        f.ok(&["remove", KEY, "--life", "0"], Value::Null)["life"],
        0
    );
    f.err(&["remove", KEY, "--life", "70"], Value::Null, "gone");
    f.err(&["make"], of(70), "removed");
    let made = f.ok(&["make"], of(71));
    assert_eq!(made["file"]["branch"], "topic");
    f.free(KEY, turn("impl"));
    assert_eq!(
        f.ok(&["remove", KEY, "--life", "71"], Value::Null)["life"],
        71
    );

    // A mark that does not say which life ended stays unknown.
    let mark = f.root.join("work/.tasks/.removed-demo-12");
    let mut record: Value = serde_json::from_slice(&fs::read(&mark).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("life");
    fs::write(&mark, record.to_string()).unwrap();
    f.err(&["remove", KEY, "--life", "90"], Value::Null, "gone");
    f.err(&["make"], of(91), "removed");
}

#[test]
fn a_removal_by_id_is_answered_from_its_record_across_lives_and_claims() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    fs::write(worker.join("src/draft"), "save this").unwrap();
    f.free(KEY, turn("impl"));

    let first = f.ok(
        &["remove", KEY, "--salvage", "--life", "0", "--id", "req-0"],
        Value::Null,
    );
    assert_eq!(first["id"], "req-0");
    assert_eq!(first["life"], 0);
    assert!(first.get("repeated").is_none());
    let patch = first["salvage"].as_str().unwrap().to_owned();

    // Repeated while absent.
    let again = f.ok(
        &["remove", KEY, "--salvage", "--life", "0", "--id", "req-0"],
        Value::Null,
    );
    assert_eq!(again["repeated"], true);
    assert_eq!(again["id"], "req-0");
    assert_eq!(again["life"], 0);
    assert_eq!(again["salvage"], patch);

    // A plain request without `--salvage` never gets a salvage path back.
    let (code, plain) = f.call(
        &["remove", KEY, "--life", "0", "--id", "req-0"],
        Value::Null,
    );
    assert_eq!((code, &plain["code"]), (1, &json!("gone")));
    assert!(plain.get("salvage").is_none(), "{plain}");

    // Life 70 opens the place: `req-0` removes nothing, whether in use or idle.
    let second = dir(&f.ok(&["make"], of(70)));
    let in_use = f.ok(
        &["remove", KEY, "--salvage", "--life", "0", "--id", "req-0"],
        Value::Null,
    );
    assert_eq!(in_use, again);
    assert!(second.join("user.json").is_file());
    f.free(KEY, turn("impl"));
    let idle = f.ok(
        &["remove", KEY, "--salvage", "--life", "0", "--id", "req-0"],
        Value::Null,
    );
    assert_eq!(idle, again);
    assert!(second.join("src/README").is_file());

    // Life 70 is removed under its own id; both ids remain answerable afterwards.
    let done70 = f.ok(
        &["remove", KEY, "--life", "70", "--id", "req-70"],
        Value::Null,
    );
    assert_eq!(done70["id"], "req-70");
    assert_eq!(done70["life"], 70);
    assert!(done70.get("repeated").is_none());
    let mut expected70 = done70.clone();
    expected70["repeated"] = true.into();
    assert_eq!(
        f.ok(
            &["remove", KEY, "--life", "70", "--id", "req-70"],
            Value::Null
        ),
        expected70
    );
    assert_eq!(
        f.ok(
            &["remove", KEY, "--salvage", "--life", "0", "--id", "req-0"],
            Value::Null
        ),
        again
    );

    // Opened in life 71 and in use: both earlier ids still answer without touching life 71.
    let third = dir(&f.ok(&["make"], of(71)));
    assert_eq!(
        f.ok(
            &["remove", KEY, "--salvage", "--life", "0", "--id", "req-0"],
            Value::Null
        ),
        again
    );
    assert_eq!(
        f.ok(
            &["remove", KEY, "--life", "70", "--id", "req-70"],
            Value::Null
        ),
        expected70
    );
    assert!(third.join("user.json").is_file());
}

#[test]
fn a_refused_removal_records_no_id() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    fs::write(worker.join("src/draft"), "draft").unwrap();
    f.err(
        &["remove", KEY, "--life", "0", "--id", "req-1"],
        Value::Null,
        "in-use",
    );
    f.free(KEY, turn("impl"));
    f.err(
        &["remove", KEY, "--life", "0", "--id", "req-1"],
        Value::Null,
        "not-on-forge",
    );
    fs::remove_file(worker.join("src/draft")).unwrap();
    let done = f.ok(
        &["remove", KEY, "--life", "0", "--id", "req-1"],
        Value::Null,
    );
    assert_eq!(done["id"], "req-1");
    assert!(done.get("repeated").is_none());

    // A `gone` refusal records no id either, so a late retry after a later life is `later-life`.
    let f = Fixture::new();
    f.err(
        &["remove", KEY, "--life", "0", "--id", "req-gone"],
        Value::Null,
        "gone",
    );
    f.ok(&["make"], of(70));
    f.err(
        &["remove", KEY, "--life", "0", "--id", "req-gone"],
        Value::Null,
        "later-life",
    );
}

#[test]
fn a_cut_short_removal_finishes_on_retry_by_id_and_respects_life() {
    // Retrying a cut-short removal by its id finishes cleanup first and sets `repeated`.
    let f = Fixture::new();
    f.ok(&["make"], make());
    f.free(KEY, turn("impl"));
    let reference = f.root.join("work/clones/demo/refs/heads/q12-fix");
    let blocked = reference.with_extension("lock");
    let retired = f.root.join("work/.tasks/.retired-demo-12");
    fs::write(&blocked, "held").unwrap();
    f.err(
        &["remove", KEY, "--life", "0", "--id", "req-cut"],
        Value::Null,
        "tree",
    );
    assert!(retired.is_dir());
    fs::remove_file(&blocked).unwrap();
    let finished = f.ok(
        &["remove", KEY, "--life", "0", "--id", "req-cut"],
        Value::Null,
    );
    assert_eq!(finished["id"], "req-cut");
    assert_eq!(finished["life"], 0);
    assert_eq!(finished["repeated"], true);
    assert!(!retired.exists() && !reference.exists());
    assert_eq!(
        f.ok(
            &["remove", KEY, "--life", "0", "--id", "req-cut"],
            Value::Null
        ),
        finished
    );

    // A later life's removal finishes an earlier cut-short removal, advances the mark and answers `gone`.
    let f = Fixture::new();
    f.ok(&["make"], make());
    f.free(KEY, turn("impl"));
    let reference = f.root.join("work/clones/demo/refs/heads/q12-fix");
    let blocked = reference.with_extension("lock");
    let retired = f.root.join("work/.tasks/.retired-demo-12");
    fs::write(&blocked, "held").unwrap();
    f.err(&["remove", KEY, "--life", "0"], Value::Null, "tree");
    assert!(retired.is_dir());
    fs::remove_file(&blocked).unwrap();
    f.err(&["remove", KEY, "--life", "70"], Value::Null, "gone");
    assert!(!retired.exists() && !reference.exists());
    f.err(&["make"], of(70), "removed");
    assert_eq!(f.ok(&["make"], of(71))["reused"], false);

    // An earlier life's removal leaves a later life's cut-short removal alone.
    let f = Fixture::new();
    f.ok(&["make"], of(70));
    f.free(KEY, turn("impl"));
    let reference = f.root.join("work/clones/demo/refs/heads/q12-fix");
    let blocked = reference.with_extension("lock");
    let retired = f.root.join("work/.tasks/.retired-demo-12");
    fs::write(&blocked, "held").unwrap();
    f.err(&["remove", KEY, "--life", "70"], Value::Null, "tree");
    assert!(retired.is_dir());
    f.err(&["remove", KEY, "--life", "0"], Value::Null, "gone");
    assert!(retired.is_dir());
    fs::remove_file(&blocked).unwrap();
    let done = f.ok(&["remove", KEY, "--life", "70"], Value::Null);
    assert_eq!(done["life"], 70);
    assert!(!retired.exists());
}

#[test]
fn a_main_tree_removal_supports_id_across_recreations_and_refuses_life() {
    const MAIN: &str = "host-a=demo";
    let f = Fixture::new();
    let ask = json!({"kind":"main","repo":"demo","user":build()});
    let main = dir(&f.ok(&["make"], ask.clone()));
    f.free(MAIN, build());
    f.err(&["remove", MAIN, "--life", "0"], Value::Null, "bad-request");

    let first = f.ok(&["remove", MAIN, "--id", "main-1"], Value::Null);
    assert_eq!(first["id"], "main-1");
    assert!(first.get("life").is_none());
    assert!(first.get("repeated").is_none());
    let mut expected1 = first.clone();
    expected1["repeated"] = true.into();
    assert_eq!(
        f.ok(&["remove", MAIN, "--id", "main-1"], Value::Null),
        expected1
    );

    // Recreated and in use: `main-1` removes nothing.
    f.ok(&["make"], ask.clone());
    assert_eq!(
        f.ok(&["remove", MAIN, "--id", "main-1"], Value::Null),
        expected1
    );
    assert!(main.join("user.json").is_file());
    f.free(MAIN, build());

    let second = f.ok(&["remove", MAIN, "--id", "main-2"], Value::Null);
    assert_eq!(second["id"], "main-2");
    assert!(second.get("repeated").is_none());
    let mut expected2 = second.clone();
    expected2["repeated"] = true.into();

    // Recreated again: both earlier ids still answer without removing the new tree.
    f.ok(&["make"], ask);
    assert_eq!(
        f.ok(&["remove", MAIN, "--id", "main-1"], Value::Null),
        expected1
    );
    assert_eq!(
        f.ok(&["remove", MAIN, "--id", "main-2"], Value::Null),
        expected2
    );
    assert!(main.join("user.json").is_file());
}

#[test]
fn invalid_remove_arguments_are_refused() {
    let f = Fixture::new();
    for bad in [
        &["remove", KEY, "--life", "-1"][..],
        &["remove", KEY, "--life", "abc"][..],
        &["remove", KEY, "--life", "01"][..],
        &["remove", KEY, "--id", ""][..],
        &["remove", KEY, "--id", "bad id"][..],
        &["remove", KEY, "--id", "a.b"][..],
        &["remove", KEY, "--opening", ""][..],
        &["remove", KEY, "--opening", "a.b"][..],
        &["remove", "host-a=demo", "--opening", "a"][..],
    ] {
        f.err(bad, Value::Null, "bad-request");
    }
    for usage in [
        &["remove", KEY, "--life"][..],
        &["remove", KEY, "--id"][..],
        &["remove", KEY, "--life", "0", "--life", "1"][..],
        &["remove", KEY, "--id", "a", "--id", "b"][..],
        &["remove", KEY, "--opening"][..],
        &["remove", KEY, "--life", "0", "--opening", "a"][..],
        &["remove", KEY, "--salvage", "--salvage"][..],
        &["remove", KEY, "--unknown"][..],
        &["remove", "worker", "demo", "12", "--life", "0"][..],
    ] {
        let out = f.command(usage).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{usage:?}");
        assert!(out.stdout.is_empty(), "{usage:?}");
    }
}

#[test]
fn make_and_copy_report_earlier_salvages_while_they_remain() {
    let f = Fixture::new();
    let first = f.ok(&["make"], make());
    assert!(first.get("saved").is_none(), "{first}");
    let worker = dir(&first);
    let debug = dir(&f.ok(&["copy"], copy("debug", &f.head)));
    for tree in [&worker, &debug] {
        fs::write(tree.join("src/draft"), "save this edit").unwrap();
    }
    f.free(KEY, turn("impl"));
    f.free(&format!("{KEY}=debug"), turn("debug"));
    let saved0 = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let index = saved0["salvage"].as_str().unwrap().to_owned();
    let patches: Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    let inner: Vec<String> = patches
        .as_object()
        .unwrap()
        .values()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(inner.len(), 2);

    // Life 70: both `make` and `copy` report the earlier salvage as `remove` named it.
    let made70 = f.ok(&["make"], of(70));
    assert_eq!(made70["saved"], json!([index]));
    let worker70 = dir(&made70);
    f.free(KEY, turn("impl"));
    for (purpose, mut req) in [
        ("test", copy("test", &f.head)),
        ("debug", copy("debug", &f.head)),
        ("gate", f.gate()),
    ] {
        if purpose != "gate" {
            req["life"] = 70.into();
        }
        let copied = f.ok(&["copy"], req);
        assert_eq!(copied["saved"], json!([index]), "{purpose}: {copied}");
        let user = if purpose == "gate" {
            build()
        } else {
            turn(purpose)
        };
        f.free(&format!("{KEY}={purpose}"), user);
    }

    // Second salvage in life 70: life 71 sees both salvages.
    fs::write(worker70.join("src/draft2"), "second").unwrap();
    let saved70 = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let patch2 = saved70["salvage"].as_str().unwrap().to_owned();
    let made71 = f.ok(&["make"], of(71));
    assert_eq!(made71["saved"], json!([index, patch2]));

    // Removing the index leaves its inner patches, which are still reported.
    fs::remove_file(&index).unwrap();
    let retry71 = f.ok(&["make"], of(71));
    let listed = retry71["saved"].as_array().unwrap();
    for path in inner.iter().chain([&patch2]) {
        assert!(listed.contains(&json!(path)), "{listed:?} missing {path}");
    }

    // Once every salvage file is gone, `saved` is absent.
    for path in inner.iter().chain([&patch2]) {
        fs::remove_file(path).unwrap();
    }
    let clean71 = f.ok(&["make"], of(71));
    assert!(clean71.get("saved").is_none(), "{clean71}");
    f.free(KEY, turn("impl"));
    let mut test71 = copy("test", &f.head);
    test71["life"] = 71.into();
    assert!(f.ok(&["copy"], test71).get("saved").is_none());
    f.free(&format!("{KEY}=test"), turn("test"));

    // Clean removal (even with loose files copied to `kept`) leaves no `saved`.
    fs::write(worker70.join("measured.txt"), "42 ms").unwrap();
    let clean_rm = f.ok(&["remove", KEY], Value::Null);
    assert!(clean_rm["kept"]["dir"].is_string());
    let made72 = f.ok(&["make"], of(72));
    assert!(made72.get("saved").is_none(), "{made72}");
    f.free(KEY, turn("impl"));

    // A kept-whole place is also reported in `saved` until moved away.
    fs::write(worker70.join("task.json"), "{").unwrap();
    let whole = f.ok(&["remove", KEY, "--salvage"], Value::Null);
    let kept_dir = whole["salvage"].as_str().unwrap().to_owned();
    let made73 = f.ok(&["make"], of(73));
    assert_eq!(made73["saved"], json!([kept_dir]));
    fs::rename(&kept_dir, f.root.join("dealt-with")).unwrap();
    assert!(f.ok(&["make"], of(73)).get("saved").is_none());
}

/// Review of #5335: moving a salvage patch away after a cut-short removal of a later life
/// must not let recovery drop the mark back to the checkout's own earlier life.
#[test]
fn recovery_after_a_lost_patch_preserves_the_recorded_ended_life() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], of(70)));
    fs::write(worker.join("src/draft"), "draft").unwrap();
    f.free(KEY, turn("impl"));
    let reference = f.root.join("work/clones/demo/refs/heads/q12-fix");
    let blocked = reference.with_extension("lock");
    let retired = f.root.join("work/.tasks/.retired-demo-12");
    fs::write(&blocked, "held").unwrap();
    f.err(
        &["remove", KEY, "--salvage", "--life", "80", "--id", "req-80"],
        Value::Null,
        "tree",
    );
    assert!(retired.is_dir());

    // Move the patch away so `is_whole` fails, then clear the ref lock.
    let mark_path = f.root.join("work/.tasks/.removed-demo-12");
    let mark: Value = serde_json::from_slice(&fs::read(&mark_path).unwrap()).unwrap();
    let patch = PathBuf::from(mark["result"]["salvage"].as_str().unwrap());
    fs::rename(&patch, f.root.join("moved.patch")).unwrap();
    fs::remove_file(&blocked).unwrap();

    // A late removal of life 70 must not take over or lower the ended life to 70.
    f.err(
        &["remove", KEY, "--salvage", "--life", "70"],
        Value::Null,
        "gone",
    );
    assert!(retired.is_dir());

    // Retrying the original removal finishes recovery and keeps life 80 ended.
    let kept = f.ok(
        &["remove", KEY, "--salvage", "--life", "80", "--id", "req-80"],
        Value::Null,
    );
    assert_eq!(kept["life"], 80);
    assert_eq!(kept["id"], "req-80");
    assert_eq!(kept["repeated"], true);
    assert!(!retired.exists());
    f.err(&["make"], of(80), "removed");
    assert_eq!(f.ok(&["make"], of(81))["reused"], false);
}

/// Review of #5335: an unreadable `.main/.gone-<repo>` fails closed instead of counting as
/// empty history and allowing a duplicate removal or overwriting earlier ids.
#[test]
fn an_unreadable_main_receipt_fails_closed() {
    const MAIN: &str = "host-a=demo";
    let f = Fixture::new();
    let ask = json!({"kind":"main","repo":"demo","user":build()});
    let main = dir(&f.ok(&["make"], ask.clone()));
    f.free(MAIN, build());
    let first = f.ok(&["remove", MAIN, "--id", "main-a"], Value::Null);
    let mut expected = first.clone();
    expected["repeated"] = true.into();

    f.ok(&["make"], ask);
    f.free(MAIN, build());
    let gone = f.root.join("work/.main/.gone-demo");
    let saved = fs::read(&gone).unwrap();

    // Corrupted JSON, incomplete receipts, bad history and a directory all refuse removal.
    for bad in [
        "{",
        "{}",
        r#"{"result":{"key":"host-a=other","dir":"work/.main/demo","freed_bytes":0,"deregistered":false,"salvage":null}}"#,
        r#"{"result":{"key":"host-a=demo","salvage":null}}"#,
        r#"{"result":{"key":"host-a=demo","dir":"work/.main/demo","freed_bytes":0,"deregistered":false,"salvage":123}}"#,
        r#"{"result":{"key":"host-a=demo","dir":"work/.main/demo","freed_bytes":0,"deregistered":false,"salvage":null},"earlier":[{}]}"#,
        r#"{"result":{"key":"host-a=demo","dir":"work/.main/demo","freed_bytes":0,"deregistered":false,"salvage":null},"earlier":[{"key":"host-a=demo","salvage":null,"id":"main-a"}]}"#,
        r#"{"result":{"key":"host-a=demo","dir":"work/.main/demo","freed_bytes":0,"deregistered":false,"salvage":null},"ids":["bad id"]}"#,
    ] {
        fs::write(&gone, bad).unwrap();
        for args in [
            &["remove", MAIN][..],
            &["remove", MAIN, "--id", "main-a"][..],
            &["remove", MAIN, "--id", "main-b"][..],
            &["remove", MAIN, "--salvage", "--id", "main-b"][..],
        ] {
            f.err(args, Value::Null, "bad-request");
            assert!(main.join("src/README").is_file(), "{bad} {args:?}");
            assert_eq!(fs::read_to_string(&gone).unwrap(), bad, "{bad} {args:?}");
        }
    }
    fs::remove_file(&gone).unwrap();
    fs::create_dir(&gone).unwrap();
    for args in [
        &["remove", MAIN][..],
        &["remove", MAIN, "--id", "main-a"][..],
        &["remove", MAIN, "--id", "main-b"][..],
        &["remove", MAIN, "--salvage", "--id", "main-b"][..],
    ] {
        f.err(args, Value::Null, "tree");
        assert!(main.join("src/README").is_file(), "{args:?}");
        assert!(gone.is_dir(), "{args:?}");
    }

    // Restoring `.gone-demo` restores replay of `main-a` and preserves it across `main-b`.
    fs::remove_dir(&gone).unwrap();
    fs::write(&gone, saved).unwrap();
    assert_eq!(
        f.ok(&["remove", MAIN, "--id", "main-a"], Value::Null),
        expected
    );
    assert!(main.join("src/README").is_file());
    let second = f.ok(&["remove", MAIN, "--id", "main-b"], Value::Null);
    assert_eq!(second["id"], "main-b");
    assert_eq!(
        f.ok(&["remove", MAIN, "--id", "main-a"], Value::Null),
        expected
    );
}

/// Review of #5335: on a never-made task, `remove --salvage --life N` marks life N and
/// answers `gone`, while `remove --salvage` without `--life` keeps `no-place`.
#[test]
fn salvage_remove_of_never_made_task_answers_gone_with_life_and_no_place_without() {
    let f = Fixture::new();
    f.err(&["remove", KEY, "--salvage"], Value::Null, "no-place");

    let f = Fixture::new();
    f.err(
        &["remove", KEY, "--salvage", "--life", "70"],
        Value::Null,
        "gone",
    );
    f.err(&["make"], of(70), "removed");
    assert_eq!(f.ok(&["make"], of(71))["reused"], false);
}

/// Review of #5335: replaying an `--id` after a later life opened and removed the place
/// keeps a small `kept.files` list intact (below the 64 KiB answer limit).
#[test]
fn replaying_id_across_later_lives_keeps_small_kept_files() {
    let f = Fixture::new();
    let worker = dir(&f.ok(&["make"], make()));
    fs::write(worker.join("measured.txt"), "42 ms").unwrap();
    f.free(KEY, turn("impl"));

    let first = f.ok(
        &["remove", KEY, "--life", "0", "--id", "req-kept"],
        Value::Null,
    );
    assert_eq!(first["kept"]["files"], json!(["demo-12/measured.txt"]));
    assert_eq!(first["kept"]["left"], json!([]));
    let immediate = f.ok(
        &["remove", KEY, "--life", "0", "--id", "req-kept"],
        Value::Null,
    );
    assert_eq!(immediate["repeated"], true);
    assert_eq!(immediate["kept"], first["kept"]);

    f.ok(&["make"], of(70));
    f.free(KEY, turn("impl"));
    f.ok(
        &["remove", KEY, "--life", "70", "--id", "req-70"],
        Value::Null,
    );

    let later = f.ok(
        &["remove", KEY, "--life", "0", "--id", "req-kept"],
        Value::Null,
    );
    assert_eq!(later, immediate);
}

/// hgl-ai#6657: a removal names the opening that its caller had. Neither an opening by hand
/// in the same life nor a later life that takes the place over leaves it to a late request.
#[test]
fn a_late_removal_by_opening_leaves_a_place_that_was_opened_since() {
    let f = Fixture::new();
    let id = |made: &Value| made["opening"].as_str().unwrap().to_owned();
    let made = f.ok(&["make"], of(20));
    let (worker, first) = (dir(&made), id(&made));
    f.free(KEY, turn("impl"));
    assert_eq!(id(&f.ok(&["make"], of(20))), first);
    assert_eq!(id(&f.ok(&["copy"], f.gate())), first);
    f.free(&format!("{KEY}=gate"), build());
    f.free(KEY, turn("impl"));

    // Another caller removes it.
    assert_eq!(f.ok(&["remove", KEY], Value::Null)["opening"], first);
    let mark = f.root.join("work/.tasks/.removed-demo-12");
    let marked = fs::read(&mark).unwrap();
    let late = ["remove", KEY, "--opening", &first];
    f.err(&late, Value::Null, "gone");
    assert_eq!(fs::read(&mark).unwrap(), marked);

    // Opened by hand in life 20, then taken over in life 22: in use and idle.
    f.ok(&["reopen", KEY, "--reason", "again"], Value::Null);
    f.err(&late, Value::Null, "other-opening");
    let mut seen = vec![first.clone()];
    for life in [20, 22] {
        let made = f.ok(&["make"], of(life));
        assert_eq!(dir(&made), worker);
        assert!(!seen.contains(&id(&made)), "{made}");
        seen.push(id(&made));
        f.err(&late, Value::Null, "other-opening");
        f.free(KEY, turn("impl"));
        for old in &seen[..seen.len() - 1] {
            let ask = ["remove", KEY, "--opening", old, "--id", "end-1"];
            f.err(&ask, Value::Null, "other-opening");
        }
        assert!(worker.join("src/README").is_file());
        assert_eq!(fs::read(&mark).unwrap(), marked);
    }

    let ask = ["remove", KEY, "--opening", &seen[2], "--id", "end-1"];
    let gone = f.ok(&ask, Value::Null);
    assert_eq!(
        (&gone["life"], &gone["opening"]),
        (&json!(22), &json!(seen[2]))
    );
    assert!(!worker.exists());
    // Asked again, also once the place was opened again.
    f.ok(&["make"], of(23));
    let again = f.ok(&ask, Value::Null);
    assert_eq!(
        (&again["repeated"], &again["opening"]),
        (&json!(true), &gone["opening"])
    );
    assert!(worker.join("src/README").is_file());
}

#[test]
fn a_removal_by_opening_is_otherwise_as_one_without() {
    let f = Fixture::new();
    let made = f.ok(&["make"], make());
    let worker = dir(&made);
    // It would say that the place was opened again.
    assert!(!worker.with_file_name("life.json").exists());
    let ask = [
        "remove",
        KEY,
        "--opening",
        made["opening"].as_str().unwrap(),
    ];
    f.err(&ask, Value::Null, "in-use");
    f.free(KEY, turn("impl"));
    fs::write(worker.join("src/draft"), "draft").unwrap();
    f.err(&ask, Value::Null, "not-on-forge");
    fs::remove_file(worker.join("src/draft")).unwrap();

    let blocked = f.root.join("work/clones/demo/refs/heads/q12-fix.lock");
    let retired = f.root.join("work/.tasks/.retired-demo-12");
    fs::write(&blocked, "held").unwrap();
    f.err(&ask, Value::Null, "tree");
    fs::remove_file(&blocked).unwrap();
    // Another opening is gone, and the removal that was cut short is left alone.
    f.err(&["remove", KEY, "--opening", "x"], Value::Null, "gone");
    assert!(retired.is_dir());
    let gone = f.ok(&ask, Value::Null);
    assert_eq!(
        (&gone["life"], &gone["opening"]),
        (&json!(0), &made["opening"])
    );
    assert!(gone.get("kept").is_none(), "{gone}");
    assert!(!retired.exists());
    f.err(&["make"], make(), "removed");
}

/// The operator keeps a place whole that tree cannot save as patches.
#[test]
fn a_place_that_is_kept_whole_goes_by_its_opening() {
    let f = Fixture::new();
    let made = f.ok(&["make"], make());
    f.free(KEY, turn("impl"));
    fs::write(dir(&made).join("task.json"), "{").unwrap();
    let id = made["opening"].as_str().unwrap();
    let gone = f.ok(&["remove", KEY, "--salvage", "--opening", id], Value::Null);
    assert_eq!(gone["opening"], id);
    assert!(Path::new(gone["salvage"].as_str().unwrap()).is_dir());
}

/// Review of #6672: a place from before openings can hold a file of the task at the name of
/// the record. Neither a removal nor the next make loses it.
#[test]
fn a_file_of_the_task_at_the_name_of_the_record_is_kept() {
    let same_key = json!({"key":KEY,"opening":"x","notes":"only copy"});
    let more = json!({"record":"tree.opening.v1","key":KEY,"opening":"x","notes":"only copy"});
    let texts = [
        r#"{"id":"x"}"#.to_owned(),
        same_key.to_string(),
        more.to_string(),
    ];
    for (notes, made_again) in texts.iter().flat_map(|text| [(text, false), (text, true)]) {
        let f = Fixture::new();
        let worker = dir(&f.ok(&["make"], make()));
        f.free(KEY, turn("impl"));
        let record = worker.with_file_name("opening.json");
        fs::write(&record, notes).unwrap();
        f.err(
            &["remove", KEY, "--opening", "x"],
            Value::Null,
            "other-opening",
        );
        let name = if made_again {
            f.ok(&["make"], make());
            f.free(KEY, turn("impl"));
            "opening.json.1"
        } else {
            "opening.json"
        };
        let gone = f.ok(&["remove", KEY], Value::Null);
        assert_eq!(gone["kept"]["files"], json!([name]));
        assert_eq!(
            fs::read_to_string(dir(&gone["kept"]).join(name)).unwrap(),
            *notes
        );
    }
}
