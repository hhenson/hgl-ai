use super::*;

const TAR: &str = "artifacts/@resource/support/plain.tar";

async fn read(h: &dyn Hub, lane: &Lane, build: &Value) -> driver::Options {
    let recipe = Recipe::parse(
        "repo='demo'
        [[step]]
        name='check'
        run='tests/check'
        needs=['resource:support', 'resource:absent', 'resource:missing',
               'resource:multi']
        [[step]]
        name='other'
        run='tests/other'
        needs=['resource:multi/other']",
    )
    .unwrap();
    let mut opts = driver::Options::default();
    let (send, _) = tokio::sync::watch::channel(Value::Null);
    Pieces::of(h, lane, build)
        .supply(&recipe, &mut opts, &Cancel::default(), &send, 1 << 20)
        .await;
    opts
}

#[tokio::test(start_paused = true)]
async fn resources_follow_only_runnable_rows_of_a_valid_plan() {
    let s = Scripted::new().await;
    let recipe = Recipe::parse(
        "repo='demo'
        [[step]]
        name='check'
        run='tests/check'
        needs=['resource:check']
        [[step]]
        name='other'
        run='tests/other'
        needs=['resource:other']",
    )
    .unwrap();
    let (send, _) = tokio::sync::watch::channel(Value::Null);
    let mut pieces = Pieces::of(&s.h, &s.lane, &s.build);
    let mut opts = driver::Options {
        plan: Some(serde_json::from_value(json!([{"name":"check"}])).unwrap()),
        ..Default::default()
    };
    let cancel = Cancel::default();
    // A partial plan is invalid even for a step it does name.
    pieces
        .supply(&recipe, &mut opts, &cancel, &send, 1 << 20)
        .await;
    assert!(opts.resources.is_empty());
    opts.plan = Some(
        serde_json::from_value(json!([
            {"name":"check"}, {"name":"other","selection":"unrelated"}
        ]))
        .unwrap(),
    );
    pieces
        .supply(&recipe, &mut opts, &cancel, &send, 1 << 20)
        .await;
    assert_eq!(opts.resources.len(), 1);
    assert!(opts.resources.contains_key("resource:check"));

    opts.resources.clear();
    opts.plan = None;
    opts.without = Some("check".into());
    pieces
        .supply(&recipe, &mut opts, &cancel, &send, 1 << 20)
        .await;
    assert_eq!(opts.resources.len(), 1);
    assert!(opts.resources.contains_key("resource:other"));
}

#[tokio::test(start_paused = true)]
async fn only_the_verified_build_key_is_shared_until_the_last_reader_leaves() {
    let Scripted {
        memory: _memory,
        builder,
        h,
        lane,
        mut build,
        mut asks,
        dir: _dir,
        ..
    } = Scripted::new().await;
    let bytes = resource::fixture();
    let key = "1".repeat(64);
    build["resources"] = json!([
        {"name":"support","mode":"plain","key":key,"status":"made",
         "artifact":TAR,"digest":hex::encode(Sha256::digest(&bytes))},
        {"name":"missing","mode":"plain","status":"missing","key":key},
        {"name":"multi","mode":"plain","status":"missing","key":key},
        {"name":"multi","mode":"debug","status":"missing","key":key}
    ]);
    let serve = async {
        while let Some(d) = asks.next().await {
            let d = d.unwrap();
            let m = d.message.as_ref().unwrap();
            assert_eq!(m.body["id"], BUILD);
            assert_eq!(m.body["step"], TAR);
            let value = json!({"size":bytes.len(),"mode":0o644,"data":STANDARD.encode(&bytes)});
            let reply = Reply::value(value).body(&m.env.id);
            builder.answer(m, reply).await.unwrap();
            d.ack().await.unwrap();
        }
    };
    let reads = async {
        let (first, second) = tokio::join!(read(&h, &lane, &build), read(&h, &lane, &build));
        let id = "resource:support";
        let item = &first.resources[id];
        assert_eq!(item.record.status, "taken");
        assert_eq!(item.record.key.as_ref(), Some(&key));
        let path = item.directory.as_ref().unwrap().path().to_owned();
        assert_eq!(fs::read(path.join("version")).unwrap(), b"one");
        assert_eq!(
            second.resources[id].directory.as_ref().unwrap().path(),
            path
        );
        for (need, why) in [
            ("resource:absent", "absent"),
            ("resource:missing", "missing"),
            ("resource:multi", "ambiguous"),
            ("resource:multi/other", "mode mismatch"),
        ] {
            let item = &first.resources[need];
            assert_eq!(item.record.reason.as_deref(), Some(why));
            assert!(item.directory.is_none());
        }
        drop(first);
        assert_eq!(fs::read(path.join("version")).unwrap(), b"one");
        // A reader still owns this directory. A same-size edit must not
        // reach a new reader or cause the old tree to be repaired in place.
        let version = path.join("version");
        fs::set_permissions(&version, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&version, b"two").unwrap();
        fs::set_permissions(&version, fs::Permissions::from_mode(0o400)).unwrap();
        let next = read(&h, &lane, &build).await;
        let fresh = next.resources[id].directory.as_ref().unwrap().path();
        assert_ne!(fresh, path);
        assert_eq!(fs::read(fresh.join("version")).unwrap(), b"one");
        assert_eq!(fs::read(&version).unwrap(), b"two");
        fs::remove_file(fresh.join("version")).unwrap();
        let repaired = read(&h, &lane, &build).await;
        let current = repaired.resources[id].directory.as_ref().unwrap().path();
        assert_ne!(current, fresh);
        assert_eq!(fs::read(current.join("version")).unwrap(), b"one");
        assert!(fresh.exists());
        build["resources"][0]["status"] = "taken".into();
        build["resources"][0]["key"] = "2".repeat(64).into();
        let other = read(&h, &lane, &build).await;
        assert_ne!(
            other.resources[id].directory.as_ref().unwrap().path(),
            current
        );
        drop(second);
        assert!(!path.exists());
        build["resources"][0]["digest"] = "0".repeat(64).into();
        let bad = read(&h, &lane, &build).await;
        let item = &bad.resources[id];
        assert!(item.directory.is_none());
        assert_eq!(item.record.reason.as_deref(), Some("digest mismatch"));
    };
    tokio::select! {
        () = serve => panic!("builder ended early"),
        () = reads => {}
    }
}
