//! hgl-ai#6591: a claim that another builder made reaches its owner without the owner's own
//! delivery of the landing.
use super::{
    away::{doc, landing},
    *,
};

use hgl_ai_kit::Clock as _;

const JOINED: &str = "host-c";

/// The builder of `site` as `host`, on Linux, with `peers` that are too.
async fn linux(site: &Site, host: &str, peers: &[&str]) -> Worker {
    let mut cfg = site.worker.lane.cfg.clone();
    let mut like = cfg.peers.pop_first().unwrap().1;
    like.platform = Platform::Linux;
    like.arch = "x86_64".into();
    cfg.host = host.into();
    cfg.peers = peers
        .iter()
        .map(|peer| (peer.to_string(), like.clone()))
        .collect();
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.arch = "x86_64".into();
    if site.worker.lane.cfg.script.is_none() {
        let local = Local::new(
            lane.cfg.root.clone(),
            Default::default(),
            Default::default(),
        );
        lane.exec = Arc::new(local.on_platform(Platform::Linux));
    }
    Worker::new(lane)
}

/// Host-a and host-b serve, and take no new build. Host-c joins, and its event consumer is
/// still at an older landing when host-a claims the artifact of a new one for it.
#[tokio::test(start_paused = true)]
async fn a_builder_that_joined_later_takes_the_claim_that_another_made_for_it() {
    for wake_lost in [false, true] {
        let (memory, clock) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let first = linux(&a, LINUX, &[MAC, JOINED]).await;
        let second = linux(&b, MAC, &[LINUX, JOINED]).await;
        a.control("draining").await;
        b.control("draining").await;

        let mut c = Site::scripted(&memory, JOINED).await;
        c.worker = linux(&c, JOINED, &[LINUX, MAC]).await;
        let ownership = c.worker.start(c.h.clone()).await.unwrap();
        let service = c.serve().await;
        c.worker.admit();
        let mut signs =
            c.h.doc_watch(&format!("doc.builder.sign.{JOINED}"))
                .await
                .unwrap();
        while signs.next().await.unwrap().unwrap().value["runs"] != true {}
        // The watch of the wakes gives its first value, if there is one, before the landing.
        tokio::task::yield_now().await;

        let (event, id, claim) = landing();
        let mut old = event.to_json();
        old["env"]["id"] = "older-landing".into();
        old["env"]["time"] = "20261201T000000Z".into();
        let bytes = serde_json::to_vec(&old).unwrap();
        let older = Message::decode(&bytes, hgl_ai_kit::Place::new("EVT", 1)).unwrap();
        let older = next_id(&older, "demo-linux-x86_64");
        let behind = memory.gate(&format!("get:{}", landing::claim_doc(&older)));
        memory.inject("evt.lander.landed", bytes);
        behind.reached().await;

        if wake_lost {
            memory.cut(landing::WAKE, 0);
        }
        let h = a.h.as_ref();
        let mut builds = h.doc_watch(&key(&id)).await.unwrap();
        first.handle(a.h.clone(), &event).await.unwrap();
        second.handle(b.h.clone(), &event).await.unwrap();
        assert_eq!(doc(h, &claim).await["host"], JOINED);
        if wake_lost {
            assert!(h.doc_get(&key(&id)).await.unwrap().is_none());
            let look = crate::waits::Waits::default().claim_look;
            clock.advance(chrono::Duration::from_std(look).unwrap());
        }
        let row = loop {
            let row = builds.next().await.unwrap().unwrap().value;
            if !row.is_null() {
                break row;
            }
        };
        assert_eq!(row["host"], JOINED, "{row}");
        assert_eq!(row["landing"], doc(h, &claim).await["landing"]);

        behind.open();
        service.stop().await.unwrap();
        ownership.abort();
        for worker in [&c.worker, &first, &second] {
            away::stop(worker).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn health_warns_of_a_claim_without_a_build_after_the_set_time() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let h = a.h.as_ref();
    let limit = chrono::Duration::from_std(a.worker.lane.cfg.waits.get().claim_late).unwrap();
    let id = format!("{}-7a6b5c", clock.now().format("%Y%m%d-%H%M%S"));
    let other = format!("{}-7a6b5d", clock.now().format("%Y%m%d-%H%M%S"));
    for (id, host) in [(&id, LINUX), (&other, MAC)] {
        h.doc_create(&landing::claim_doc(id), json!({"host":host}))
            .await
            .unwrap();
    }
    clock.advance(limit);
    let check = a.worker.claims_check(h).await;
    assert_eq!(check.level, hgl_ai_kit::Level::Ok, "{check:?}");
    clock.advance(chrono::Duration::seconds(1));
    let check = a.worker.claims_check(h).await;
    assert_eq!(check.level, hgl_ai_kit::Level::Warn, "{check:?}");
    assert!(check.detail.contains(&id), "{check:?}");
    assert!(check.detail.starts_with("1 of 1 "), "{check:?}");
    h.doc_create(&key(&id), record(&id, "queued"))
        .await
        .unwrap();
    let check = a.worker.claims_check(h).await;
    assert_eq!(check.level, hgl_ai_kit::Level::Ok, "{check:?}");
}
