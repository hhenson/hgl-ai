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

/// hgl-ai#6604: the pieces of one file through the service, one after the other and eight
/// at once. Shows the rate with `--nocapture`.
#[cfg(feature = "integration")]
#[tokio::test(flavor = "multi_thread")]
async fn jetstream_gives_a_file_in_pieces_without_a_document() {
    use hgl_ai_kit::{
        Clock,
        testing::layout::{LaidOut, Layout},
    };
    const SIZE: usize = 64 << 20;
    const PIECE: usize = 756 << 10;
    let layout = Layout::built().unwrap();
    let live = LaidOut::start(&layout, &["builder.host-a", "tester.host-b"]).await;
    let clock = Arc::new(hgl_ai_kit::UtcClock);
    let connect = async |name: &str| live.connect(name, clock.clone()).await.unwrap();
    let h: Bus = Arc::new(connect("builder.host-a").await);
    let tester = connect("tester.host-b").await;
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), b"").await;
    let report = root.path().join("artifacts").join(FIRST);
    let bytes: Vec<u8> = (0..SIZE).map(|n| (n / 7) as u8).collect();
    std::fs::write(report.join("check/report"), &bytes).unwrap();
    let running = Builder::service(h.clone())
        .start(Builder::new(Contracts::built().unwrap(), worker))
        .await
        .unwrap();
    let documents = async || {
        let stream = live.admin().get_stream("KV_doc_builder").await.unwrap();
        stream.cached_info().state.last_sequence
    };
    let before = documents().await;
    for at_once in [1, 8] {
        let start = std::time::Instant::now();
        let pieces = futures::stream::iter((0..SIZE).step_by(PIECE)).map(|from| {
            let (tester, clock) = (&tester, &clock);
            async move {
                let mut body = json!({"id":FIRST,"step":STEP,"large":true,
                    "bytes":format!("{from}-{}", from + PIECE)});
                if let Some(last) = from.checked_sub(at_once * PIECE) {
                    body["taken"] = format!("{at_once}-{last}").into();
                }
                let draft = Draft::new("req.builder.artifact", body)
                    .id(format!("{at_once}-{from}"))
                    .host("host-a");
                let until = clock.now() + chrono::Duration::seconds(60);
                let Answer::Reply(m) = tester.request(draft, until).await.unwrap() else {
                    panic!("no reply for {from}")
                };
                assert!(m.encode().len() <= 1 << 20);
                let value = Reply::of(&m.body).unwrap().1.value.unwrap();
                let piece = STANDARD.decode(value["data"].as_str().unwrap()).unwrap();
                assert_eq!(piece.len(), PIECE.min(SIZE - from));
                piece
            }
        });
        let got: Vec<Vec<u8>> = pieces.buffered(at_once).collect().await;
        assert!(got.concat() == bytes);
        let rate = (SIZE >> 20) as f64 / start.elapsed().as_secs_f64();
        println!("{at_once} at once: {rate:.0} MiB/s");
    }
    // A sign of life may be among them.
    let written = documents().await - before;
    assert!(written < 8, "{written} documents");
    running.stop().await.unwrap();
}
