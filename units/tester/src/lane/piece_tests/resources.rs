use super::*;

const TAR: &str = "artifacts/@resource/support/plain.tar";

fn archive() -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o644);
    header.set_size(3);
    tar.append_data(&mut header, "version", &b"one"[..])
        .unwrap();
    tar.into_inner().unwrap()
}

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
    let bytes = archive();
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
        build["resources"][0]["status"] = "taken".into();
        build["resources"][0]["key"] = "2".repeat(64).into();
        let other = read(&h, &lane, &build).await;
        assert_ne!(other.resources[id].directory.as_ref().unwrap().path(), path);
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
