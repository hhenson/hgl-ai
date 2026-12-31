//! hgl-ai#6591: a claim that another builder made reaches its owner without the owner's own
//! delivery of the landing.
use super::{away::live_among, *};
use crate::lane::scripted::{HEAD, Script, Tree};
use crate::unit::HOME;
use hgl_ai_kit::Level;
use std::time::Duration;

const JOINED: &str = "host-c";

/// The site of a builder on Linux that can build and pack the unit `demo` of a landing.
async fn site(memory: &MemoryHub, host: &str, peers: &[&str]) -> Site {
    let mut site = Site::new(memory, host).await;
    let recipe = RECIPE.replace("repo='demo'", &format!("repo='{HOME}'"));
    let task = site.root.path().canonicalize().unwrap().join("task");
    let tests = task.join("src/units/demo/tests.toml");
    fs::create_dir_all(tests.parent().unwrap()).unwrap();
    fs::write(&tests, "").unwrap();
    let mut cfg = site.worker.lane.cfg.clone();
    fs::create_dir_all(cfg.installed_recipes(HOME)).unwrap();
    fs::write(cfg.installed_recipes(HOME).join("demo"), &recipe).unwrap();
    let place = format!("{host}={HOME}={}", crate::lane::FIRST_POOL_TREE);
    let script = Script {
        recipe,
        unit: Some("demo"),
        ..Default::default()
    };
    *script.tree.lock().unwrap() = Tree {
        checkout: json!({"key":place,"dir":task}),
        list: Some(json!([])),
        ..Default::default()
    };
    cfg.script = Some(Arc::new(script));
    cfg.resources.concurrency = 1;
    // Within the time that a sign of life holds.
    cfg.waits.set(crate::waits::Waits {
        claim_look: Duration::from_secs(60),
        ..Default::default()
    });
    site.worker = Worker::new(Lane::for_shell(cfg).await.unwrap());
    site.worker = live_among(&site, peers).await;
    site
}

type Ownership = tokio::task::JoinHandle<Result<()>>;

impl Site {
    /// It takes events and requests, and gives signs of life.
    async fn admitted(&self) -> Running {
        let service = self.serve().await;
        self.worker.admit();
        let sign = format!("doc.builder.sign.{}", self.worker.lane.cfg.host);
        let mut signs = self.h.doc_watch(&sign).await.unwrap();
        while signs.next().await.unwrap().unwrap().value["runs"] != true {}
        service
    }
}

/// Start `site` and let it hear each wake there is by then, the one of its own start too: so
/// none of them can show it a claim that is made later.
async fn started(memory: &MemoryHub, site: &Site) -> Ownership {
    let wakes = || {
        let writes = memory.writes();
        writes.iter().filter(|w| w.name == landing::WAKE).count()
    };
    let before = wakes();
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    // A watch gives the last write before it, if there is one, and then each later one. The
    // look at the landings is the end of what the builder does on a wake.
    let heard = wakes() - before + before.min(1);
    assert!(heard > 0);
    let end = format!("newest:doc.builder.retire.{}.", site.worker.lane.cfg.host);
    let mut look = memory.gate(&end);
    for _ in 1..heard {
        look.reached().await;
        let next = memory.gate(&end);
        look.open();
        look = next;
    }
    look.reached().await;
    look.open();
    ownership
}

/// A landing of `demo` for Linux, and the ID of its build.
fn landing_at(name: &str, time: &str, head: &str) -> (Vec<u8>, String) {
    let mut event = landed(head).to_json();
    event["env"]["id"] = name.into();
    event["env"]["time"] = time.into();
    event["env"]["about"]["repo"] = HOME.into();
    event["body"]["units"][0]["platforms"] = json!(["linux-x86_64"]);
    let bytes = serde_json::to_vec(&event).unwrap();
    let event = Message::decode(&bytes, hgl_ai_kit::Place::new("EVT", 1)).unwrap();
    (bytes, next_id(&event, "demo-linux-x86_64"))
}

/// Host-a and host-b serve and drain. Host-c joins, and its event consumer is still at an
/// older landing when one of the others claims the artifact of a new one for it.
#[tokio::test(start_paused = true)]
async fn a_builder_that_joined_later_builds_the_claim_that_another_made_for_it() {
    for wake_lost in [false, true] {
        let (memory, clock) = fleet();
        let a = site(&memory, LINUX, &[MAC, JOINED]).await;
        let b = site(&memory, MAC, &[LINUX, JOINED]).await;
        let mut serving = Vec::new();
        for site in [&a, &b] {
            site.control("draining").await;
            let ownership = started(&memory, site).await;
            serving.push((site.admitted().await, ownership));
        }
        // Site::new gives each host a sign of life, so host-c is made only now.
        let (older, older_id) = landing_at("older-landing", "20261201T000000Z", &"b".repeat(40));
        memory.inject("evt.lander.landed", older);
        for (service, _) in &mut serving {
            service.wait(|s| s.handled.len() == 1).await;
        }

        let c = site(&memory, JOINED, &[LINUX, MAC]).await;
        let ownership = started(&memory, &c).await;
        let behind = memory.gate(&format!("get:{}", landing::claim_doc(&older_id)));
        let mut joined = c.admitted().await;
        behind.reached().await;

        if wake_lost {
            memory.cut(landing::WAKE, 0);
        }
        let h = a.h.as_ref();
        let (event, id) = landing_at("new-landing", "20261218T160000Z", HEAD);
        let mut builds = h.doc_watch(&key(&id)).await.unwrap();
        memory.inject("evt.lander.landed", event);
        for (service, _) in &mut serving {
            service.wait(|s| s.handled.len() == 2).await;
        }
        let claim = away::doc(h, &landing::claim_doc(&id)).await;
        assert_eq!(claim["host"], JOINED);
        if wake_lost {
            assert!(h.doc_get(&key(&id)).await.unwrap().is_none());
            let look = c.worker.lane.cfg.waits.get().claim_look;
            clock.advance(chrono::Duration::from_std(look).unwrap());
        }
        let row = loop {
            let row = builds.next().await.unwrap().unwrap().value;
            if !pending(&row) {
                break row;
            }
        };
        assert_eq!(row["status"], "pass", "{row}");
        assert_eq!(row["host"], JOINED);
        assert_eq!(row["purpose"], "artifact");
        assert!(landing::is_build_of(&row, &claim), "{row}");
        // Its own delivery of either landing is not handled yet.
        joined
            .wait(|s| {
                assert!(s.handled.is_empty(), "{:?}", s.handled);
                true
            })
            .await;

        behind.open();
        joined.wait(|s| s.handled.len() == 2).await;
        serving.push((joined, ownership));
        for (service, ownership) in serving {
            service.stop().await.unwrap();
            ownership.abort();
        }
        for site in [&a, &b, &c] {
            away::stop(&site.worker).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_claim_that_waits_too_long_for_its_builder_is_told_once() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let h = a.h.as_ref();
    let limit = chrono::Duration::from_std(a.worker.lane.cfg.waits.get().claim_late).unwrap();
    let mut ages = landing::ClaimAges::default();
    // The landing is weeks old. The claim is not.
    let id = "20261101-000000-7a6b5c";
    let claim = |id: &str, host: &str| (landing::claim_doc(id), json!({"host":host}));
    for (name, value) in [claim(id, LINUX), claim("20261101-000000-7a6b5d", MAC)] {
        h.doc_create(&name, value).await.unwrap();
    }
    assert!(a.worker.see_claims(h, &mut ages).await.is_empty());
    clock.advance(limit);
    assert!(a.worker.see_claims(h, &mut ages).await.is_empty());
    assert_eq!(a.worker.claims_check().level, Level::Ok);
    clock.advance(chrono::Duration::seconds(1));
    assert_eq!(a.worker.see_claims(h, &mut ages).await, [id]);
    assert!(a.worker.see_claims(h, &mut ages).await.is_empty());
    let check = a.worker.claims_check();
    assert_eq!(check.level, Level::Warn);
    assert!(check.detail.starts_with("1 of 1 "), "{check:?}");
    assert!(check.detail.contains(id), "{check:?}");

    // It moves here again: its wait begins anew.
    let (name, value) = claim(id, LINUX);
    owner::replace(h, &name, value).await.unwrap();
    assert!(a.worker.see_claims(h, &mut ages).await.is_empty());
    assert_eq!(a.worker.claims_check().level, Level::Ok);
    clock.advance(limit + chrono::Duration::seconds(1));
    assert_eq!(a.worker.see_claims(h, &mut ages).await, [id]);
    h.doc_create(&key(id), record(id, "queued")).await.unwrap();
    assert!(a.worker.see_claims(h, &mut ages).await.is_empty());
    assert_eq!(a.worker.claims_check().level, Level::Ok);
}

/// The record under the ID of a claim can go again, and another build can have the ID.
#[tokio::test(start_paused = true)]
async fn a_claim_waits_again_once_its_build_is_gone() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let h = a.h.as_ref();
    let id = "20261101-000000-7a6b5c";
    let asked = json!({"event":{"id":"landing"}});
    let claim = json!({"host":LINUX,"asked":asked,"landing":7});
    h.doc_create(&landing::claim_doc(id), claim).await.unwrap();
    let mut build = record(id, "queued");
    build["asked"] = asked;
    build["landing"] = 7.into();
    let made = h.doc_create(&key(id), build.clone()).await.unwrap();
    let late = chrono::Duration::from_std(a.worker.lane.cfg.waits.get().claim_late).unwrap();
    clock.advance(late + chrono::Duration::seconds(1));
    let mut ages = landing::ClaimAges::default();
    assert!(a.worker.see_claims(h, &mut ages).await.is_empty());
    assert_eq!(a.worker.claims_check().level, Level::Ok);

    h.doc_delete(&key(id), made).await.unwrap();
    assert_eq!(a.worker.see_claims(h, &mut ages).await, [id]);
    assert_eq!(a.worker.claims_check().level, Level::Warn);

    for (field, other) in [
        ("asked", json!({"event":{"id":"other"}})),
        ("landing", json!(8)),
    ] {
        let mut foreign = build.clone();
        foreign[field] = other;
        owner::replace(h, &key(id), foreign).await.unwrap();
        assert!(a.worker.see_claims(h, &mut ages).await.is_empty());
        assert_eq!(a.worker.claims_check().level, Level::Warn, "{field}");
    }
    owner::replace(h, &key(id), build).await.unwrap();
    assert!(a.worker.see_claims(h, &mut ages).await.is_empty());
    assert_eq!(a.worker.claims_check().level, Level::Ok);
}

/// The owner commits its submission, and the build is not created: it has the claim since
/// before that write.
#[tokio::test(start_paused = true)]
async fn a_submission_without_its_build_leaves_the_age_of_the_claim() {
    let (memory, clock) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let owner = live_among(&a, &[MAC]).await;
    let peer = live_among(&b, &[LINUX]).await;
    a.control("draining").await;
    b.control("draining").await;
    let h = a.h.as_ref();
    let (event, id, name) = away::landing();
    peer.handle(b.h.clone(), &event).await.unwrap();
    let made = h.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(made.value["host"], LINUX);

    let limit = chrono::Duration::from_std(owner.lane.cfg.waits.get().claim_late).unwrap();
    clock.advance(limit);
    sign(h, LINUX).await;
    memory.cut(&key(&id), 0);
    assert!(owner.handle(a.h.clone(), &event).await.is_err());
    let mut claim = h.doc_get(&name).await.unwrap().unwrap();
    assert_eq!(claim.value["submission"]["status"], "queued");
    assert!(claim.created > made.created);
    assert!(h.doc_get(&key(&id)).await.unwrap().is_none());
    let mut ages = landing::ClaimAges::default();
    assert!(owner.see_claims(h, &mut ages).await.is_empty());
    clock.advance(chrono::Duration::seconds(1));
    assert_eq!(owner.see_claims(h, &mut ages).await, [id]);

    // Another host has it only from the write that gives it.
    landing::assign(&mut claim, MAC);
    assert!(claim.value["since"].is_null());
    away::stop(&owner).await;
    away::stop(&peer).await;
}

/// A served builder looks at the ages by itself, also while the look that takes claims hangs.
#[tokio::test(start_paused = true)]
async fn a_look_that_hangs_keeps_neither_the_warning_nor_health_waiting() {
    let (memory, clock) = fleet();
    let a = Site::scripted(&memory, LINUX).await;
    let h = a.h.as_ref();
    let ownership = started(&memory, &a).await;
    // Its next look at the ages is due only once the clock goes on.
    let mut seen = a.worker.claims_seen.subscribe();
    drop(seen.wait_for(|check| check.is_some()).await.unwrap());
    let hangs = memory.gate(&format!("newest:{}", landing::CLAIMS));
    owner::replace(h, landing::WAKE, json!({})).await.unwrap();
    hangs.reached().await;
    let id = "20261101-000000-7a6b5c";
    let name = landing::claim_doc(id);
    h.doc_create(&name, json!({"host":LINUX})).await.unwrap();
    let waits = a.worker.lane.cfg.waits.get();
    let late = chrono::Duration::from_std(waits.claim_late).unwrap();
    clock.advance(late + chrono::Duration::seconds(1));
    let warned = |check: &Option<hgl_ai_kit::Check>| {
        check
            .as_ref()
            .is_some_and(|check| check.level == Level::Warn)
    };
    let check = seen.wait_for(warned).await.unwrap().clone().unwrap();
    assert!(check.detail.contains(id), "{check:?}");
    assert_eq!(a.worker.claims_check(), check);

    // The hub does not answer the look itself: that ends, and says so.
    let silent = memory.gate(&format!("newest:{}", landing::CLAIMS));
    let mut ages = landing::ClaimAges::default();
    let look = a.worker.see_claims(h, &mut ages);
    tokio::pin!(look);
    assert!(look.as_mut().now_or_never().is_none());
    silent.reached().await;
    clock.advance(chrono::Duration::from_std(waits.claim_look).unwrap());
    assert!(look.await.is_empty());
    let check = a.worker.claims_check();
    assert!(check.detail.starts_with("not known: "), "{check:?}");
    ownership.abort();
}

#[tokio::test(start_paused = true)]
async fn placement_health_reports_the_failed_watch_until_it_reopens() {
    for (prefix, fault, cause) in [
        (PREFIX, Fault::Away, "watch_all"),
        ("doc.tester.run.", Fault::Lost, "watch_all"),
        (PREFIX, Fault::Short, "EOF"),
    ] {
        let (memory, clock) = fleet();
        let site = Site::new(&memory, LINUX).await;
        let h = Faulty::at(&site.h, "watch_all", prefix, fault, 1);
        let builder = Builder::new(Contracts::built().unwrap(), site.worker.clone());
        let ctx = Ctx {
            unit: "builder".into(),
            hub: h.clone(),
        };
        let follows = site.worker.follow_fences(&h);
        tokio::pin!(follows);
        assert!(follows.as_mut().now_or_never().is_none());
        let checks = builder.checks(&ctx).await;
        assert!(
            checks.iter().any(|c| c.level == Level::Warn
                && c.detail.contains(prefix)
                && c.detail.contains(cause)),
            "{checks:?}"
        );
        clock.advance(
            chrono::Duration::from_std(site.worker.lane.cfg.waits.get().look_retry).unwrap(),
        );
        assert!(follows.as_mut().now_or_never().is_none());
        assert!(
            !builder
                .checks(&ctx)
                .await
                .iter()
                .any(|c| c.level == Level::Warn && c.detail.contains(prefix))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn startup_reads_only_unsettled_claims_individually() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let h = site.h.as_ref();
    for id in [FIRST, SECOND, THIRD] {
        let asked = json!({"event":{"id":"landing","body":{"id":id}}});
        let claim = json!({"host":MAC,"asked":asked,"landing":7});
        h.doc_create(&claim_doc(id), claim).await.unwrap();
        let mut row = record(id, "pass");
        row["host"] = MAC.into();
        row["purpose"] = "artifact".into();
        row["asked"] = asked;
        row["landing"] = 7.into();
        row["published"] = (id != SECOND).into();
        if id == THIRD {
            row["asked"]["event"]["id"] = "other".into();
        }
        h.doc_create(&key(id), row).await.unwrap();
    }
    let reads = Arc::new(Mutex::new(BTreeSet::new()));
    let seen = reads.clone();
    let hub = Faulty::picked(&site.h, move |call, name, _| {
        if call == "get" {
            seen.lock().unwrap().insert(name.to_owned());
        }
        Fault::No
    });
    site.worker.resume_artifacts(hub, true).await.unwrap();
    let reads = reads.lock().unwrap();
    assert!(reads.contains(&claim_doc(SECOND)) && reads.contains(&claim_doc(THIRD)));
    assert!(!reads.iter().any(|name| name.ends_with(FIRST)), "{reads:?}");
}
