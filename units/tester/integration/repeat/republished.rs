//! The builder lost the acknowledgement of its event and published it again, later than the
//! hub knows a repeated id (hgl-ai#6295).
use super::*;
use hgl_ai_kit::testing::layout::DUPLICATE_WINDOW;

#[tokio::test]
async fn an_event_published_again_a_day_later_gives_no_second_run_and_fresh_still_does() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (mut built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1);
    let first = verdicts[0].body["id"].clone();

    p.clock
        .advance(chrono::Duration::from_std(DUPLICATE_WINDOW).unwrap());
    built["env"]["time"] = "20261220T101502Z".into();
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    assert_eq!(h.doc_keys("doc.tester.run.").await.unwrap().len(), 1);
    assert_eq!(events(&p, "evt.tester.verdict").len(), 1);
    assert_eq!(events(&p, "evt.tester.run").len(), 2);

    // A run that the owner asks for is another one, and the event does not repeat it either.
    let mut ov = fixture(&p, "override.tester.v2", "fresh.json");
    ov["body"]["item"]["id"] = first.clone();
    let reply = ask(&mut p, &mut service, "override.tester.v2", &ov).await;
    assert_eq!(reply, Reply::done());
    w.drained().await;
    built["env"]["time"] = "20261221T101502Z".into();
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 2);
    assert_eq!(verdicts[1].body["replaces"], first);
    assert_eq!(h.doc_keys("doc.tester.run.").await.unwrap().len(), 2);

    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}
