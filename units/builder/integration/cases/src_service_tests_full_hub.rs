/// On a real JetStream server: the stream holds one piece however many are read, and a
/// result that its store has no room for is saved once it has.
#[cfg(feature = "integration")]
#[tokio::test]
async fn jetstream_keeps_one_piece_and_takes_a_result_once_it_has_room() {
    use hgl_ai_kit::testing::layout::{LaidOut, Layout};
    let layout = Layout::built().unwrap();
    let identity = |unit: &str| {
        let row = layout.units.iter().find(|u| u.unit == unit).unwrap();
        match row.per_host {
            true => format!("{unit}.host-a"),
            false => unit.to_owned(),
        }
    };
    let (own, asks) = (identity("builder"), identity("tester"));
    let live = LaidOut::start(&layout, &[&own, &asks]).await;
    let clock = Arc::new(hgl_ai_kit::UtcClock);
    let h: Bus = Arc::new(live.connect(&own, clock.clone()).await.unwrap());
    let tester = live.connect(&asks, clock).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let reader = log_fixture(root.path(), h.as_ref(), b"").await;
    let report = root
        .path()
        .join("artifacts")
        .join(FIRST)
        .join("check/report");
    std::fs::write(report, vec![b'x'; 65536]).unwrap();
    let mut last = None::<String>;
    for n in 0..20 {
        let id = format!("piece-{n}");
        piece(&h, &reader, &tester, &id, last.as_deref()).await;
        last = Some(id);
    }
    let mut freed = reader.replies.freed.subscribe();
    freed.wait_for(|n| *n == 19).await.unwrap();
    let bytes = live.admin().get_stream("REPLY").await.unwrap();
    let bytes = bytes.cached_info().state.bytes;
    // A piece is 87 KB as the reply has it, and a short answer some hundred bytes.
    assert!((80_000..110_000).contains(&bytes), "{bytes}");

    let file = root.path().join("host.toml");
    std::fs::write(&file, "[builder.waits]\nresult_retry = '1s'\n").unwrap();
    let mut cfg: crate::lane::Settings =
        serde_json::from_value(json!({"host":"host-a","root":root.path(),"tree":"unused",
            "checks":"unused","toolchain":"example"}))
        .unwrap();
    cfg.waits = crate::waits::Live::of(file);
    let worker = Worker::new(Lane::new(cfg).await.unwrap());
    h.doc_create(&key(SECOND), record(SECOND, "running"))
        .await
        .unwrap();
    let mut d = get(h.as_ref(), SECOND).await.unwrap();
    d.value["status"] = "pass".into();
    let room = async |bytes: i64| {
        let stream = live.admin().get_stream("KV_doc_builder").await.unwrap();
        let mut config = stream.cached_info().config.clone();
        config.max_bytes = bytes;
        live.admin().update_stream(config).await.unwrap();
    };
    room(1).await;
    let refused = worker.finish(h.as_ref(), d.clone(), None).await;
    assert!(is_away(&refused.unwrap_err()));
    let mut ended = std::pin::pin!(worker.conclude(h.as_ref(), d, None));
    tokio::select! {
        ended = &mut ended => panic!("saved without room: {ended:?}"),
        () = room(-1) => {}
    }
    ended.await.unwrap();
    let row = get(h.as_ref(), SECOND).await.unwrap().value;
    assert_eq!(row["status"], "pass");
}
