//! The Windows artifact builder beside a Unix one, on one hub (hgl-ai#6346).
use super::*;
use crate::windows_hub::{
    self,
    tests::{Fixture, HOST as WINDOWS, TESTS as PACK},
};

const HEALTH: &str = "req.builder.health";

async fn windows(memory: &MemoryHub, root: &Path) -> (Running, windows_hub::Worker) {
    let h: Bus = Arc::new(memory.connect(&format!("builder.{WINDOWS}")));
    Fixture(root.to_owned(), Default::default()).open(&h).await
}

/// A Linux build that names no host arrives while only the Windows builder is up. In each
/// phase it stays at the hub, and the Linux builder gives its one answer.
#[tokio::test(start_paused = true)]
async fn windows_leaves_a_shared_linux_build_to_the_unix_builder() {
    for phase in ["standby", "active", "changing over"] {
        let (memory, _) = fleet();
        memory.only(HEALTH, &["operator"]);
        let dir = tempfile::tempdir().unwrap();
        let linux = Site::new(&memory, LINUX).await;
        let mut running = vec![windows(&memory, dir.path()).await];
        if phase != "standby" {
            running[0].1.activate();
        }
        if phase == "changing over" {
            // The old one drains, and its successor is up beside it.
            running[0].1.handover()();
            running.push(windows(&memory, dir.path()).await);
        }
        let bridge = memory.connect("bridge.host-b");
        let operator = memory.connect("operator");
        let until = bridge.clock().now() + chrono::Duration::seconds(30);
        let shared = bridge.request(ready(FIRST), until);
        tokio::pin!(shared);
        // Asked later, and answered: the Windows builder has read past the shared one.
        let health = Draft::new(HEALTH, json!({})).host(WINDOWS);
        let health = tokio::select! {
            biased;
            r = &mut shared => panic!("{phase}: taken by the Windows builder: {r:?}"),
            r = operator.request(health, until) => reply(r),
        };
        assert_eq!(health.env.sender, format!("builder.{WINDOWS}"), "{phase}");

        let service = linux.serve().await;
        let answer = reply(shared.await);
        assert_eq!(answer.env.sender, "builder.host-a", "{phase}");
        assert_eq!(answer.body["state"], "accepted", "{phase}: {}", answer.body);
        assert_eq!(answer.body["value"]["id"], FIRST);
        let answers = memory.replies().into_iter();
        assert_eq!(
            answers.filter(|(_, m)| m.body["id"] == "original").count(),
            1,
            "{phase}"
        );
        // No Windows instance ever had the claim on it.
        let route = "doc.builder.request-host.req.builder.run.original";
        let writes = memory.writes();
        let routes: Vec<_> = writes.iter().filter(|w| w.name == route).collect();
        assert!(!routes.is_empty(), "{phase}");
        assert!(
            routes.iter().all(|w| w.value["host"] == LINUX),
            "{phase}: {routes:?}"
        );
        for (windows, _) in &running {
            let did = windows.status();
            assert!(did.passed.is_empty() && did.deferred.is_empty(), "{did:?}");
            assert!(!did.answered.iter().any(|id| id == "original"), "{did:?}");
        }
        service.stop().await.unwrap();
        for (windows, _worker) in running {
            windows.stop().await.unwrap();
        }
        linux.worker.quiesce();
        linux.worker.drained().await;
    }
}

/// The controls: what names the Windows builder is still its own beside a Unix one. A read
/// that names no host comes to it through the Unix one while it is up (hgl-ai#6397).
#[tokio::test(start_paused = true)]
async fn windows_builds_and_reads_work_beside_the_unix_builder() {
    let (memory, clock) = fleet();
    memory.only(HEALTH, &["operator"]);
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("artifacts/pack")).unwrap();
    fs::write(dir.path().join(PACK), "pack").unwrap();
    fs::write(dir.path().join("step-0.log"), "log").unwrap();
    let linux = Site::new(&memory, LINUX).await;
    let mut service = linux.serve().await;
    // A full builder had this host before, and withdrew its sign as it stopped.
    let former = memory.connect(&format!("builder.{WINDOWS}"));
    alive::beat(&former, WINDOWS, 0, std::time::Duration::ZERO, false)
        .await
        .unwrap();
    let (mut windows, worker) = windows(&memory, dir.path()).await;
    worker.activate();
    let task = tokio::spawn(worker.run());
    let operator = memory.connect("operator");
    let until = operator.clock().now() + chrono::Duration::seconds(30);
    let ask = async |kind: &str, v: u32, body: Value| {
        let draft = Draft::new(kind, body).v(v).host(WINDOWS);
        let answer = reply(operator.request(draft, until).await);
        assert_eq!(answer.env.sender, format!("builder.{WINDOWS}"), "{kind}");
        answer.body
    };
    let build = json!({"id":FIRST,"head":"a".repeat(40),"repo":"demo","unit":"sample",
        "purpose":"artifact","platform":"windows","arch":"x86_64"});
    let accepted = ask("req.builder.run", 2, build).await;
    assert_eq!(accepted["state"], "accepted", "{accepted}");
    memory
        .until(|m| m.stored().iter().any(|s| s.subject == "evt.builder.built"))
        .await;
    assert_eq!(ask(HEALTH, 1, json!({})).await["state"], "done");
    let reads = [
        ("req.builder.log", json!({"id":FIRST,"bytes":"0-9"}), "log"),
        (
            "req.builder.artifact",
            json!({"id":FIRST,"step":PACK,"bytes":"0-9"}),
            "pack",
        ),
    ];
    for (kind, body, text) in reads.clone() {
        let got = ask(kind, 1, body).await;
        assert_eq!(got["state"], "done", "{got}");
        assert_eq!(got["value"]["data"], STANDARD.encode(text));
    }
    let row = get(linux.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["host"], WINDOWS);

    let alive = hgl_ai_kit::way::Alive::name("builder", WINDOWS).unwrap();
    memory
        .until(|m| m.writes().iter().any(|w| w.name == alive))
        .await;
    let unnamed = async |kind: &str, body: Value, id: &str| {
        let until = operator.clock().now() + chrono::Duration::seconds(30);
        reply(operator.request(Draft::new(kind, body).id(id), until).await)
    };
    for (kind, body, text) in reads.clone() {
        let id = format!("up-{text}");
        let got = unnamed(kind, body, &id).await;
        assert_eq!(got.env.sender, format!("builder.{WINDOWS}"), "{kind}");
        assert_eq!(got.body["state"], "done", "{}", got.body);
        assert_eq!(got.body["value"]["data"], STANDARD.encode(text));
        // The request and the copy that was passed on.
        let settled = settled(&memory, &id, &mut service, Some(&mut windows)).await;
        assert_eq!(settled, (2, 1), "{kind}");
    }
    // It gives no sign by which it would be offered shared builds: this is the former one.
    let sign = format!("doc.builder.sign.{WINDOWS}");
    let signs = memory.writes().into_iter().filter(|w| w.name == sign);
    assert_eq!(signs.count(), 1);

    windows.stop().await.unwrap();
    task.await.unwrap().unwrap();
    // Its last sign holds for three beats of a minute.
    clock.advance(chrono::Duration::seconds(181));
    for (kind, body, text) in reads {
        let id = format!("away-{text}");
        let got = unnamed(kind, body, &id).await;
        assert_eq!(got.env.sender, "builder.host-a", "{kind}");
        assert_eq!(got.body["state"], "refused", "{}", got.body);
        let why = got.body["reason"].as_str().unwrap();
        let away = format!("the builder of {WINDOWS} is away: last seen ");
        assert!(why.starts_with(&away), "{kind}: {why}");
        let settled = settled(&memory, &id, &mut service, None).await;
        assert_eq!(settled, (1, 1), "{kind}");
    }
    service.stop().await.unwrap();
    linux.worker.quiesce();
    linux.worker.drained().await;
}

/// Wait until each copy of the request `id` is settled where it went, after which no answer to
/// it can follow. How many copies and how many answers there are.
async fn settled(
    memory: &MemoryHub,
    id: &str,
    linux: &mut Running,
    mut windows: Option<&mut Running>,
) -> (usize, usize) {
    let stored = memory.stored().into_iter();
    let copies: Vec<_> = stored
        .filter_map(|s| s.decode().ok())
        .filter(|m| m.env.id == id)
        .collect();
    for copy in &copies {
        let service = match copy.env.host {
            Some(_) => windows.as_deref_mut().expect("passed on to no one"),
            None => &mut *linux,
        };
        service.wait(|s| s.settled.contains(&copy.place)).await;
    }
    let answers = memory.replies().into_iter();
    let answers = answers.filter(|(_, m)| m.body["id"] == id).count();
    (copies.len(), answers)
}

/// A Unix builder can have the record of a Windows build that none could run. Its own sign
/// counts for that one.
#[tokio::test(start_paused = true)]
async fn a_windows_build_that_a_unix_builder_recorded_goes_by_that_builders_sign() {
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mac = Site::new(&memory, MAC).await;
    let mut ended = record(FIRST, "not-run");
    ended["host"] = LINUX.into();
    ended["platform"] = "windows".into();
    ended["builder_job"] = true.into();
    linux.h.doc_create(&key(FIRST), ended).await.unwrap();
    let mut ask = away::again(FIRST);
    ask.env.kind = "req.builder.log".into();
    let h = mac.h.as_ref();
    mac.worker.owner_here(h, &ask).await.unwrap();
    linux.worker.withdraw(linux.h.as_ref()).await.unwrap();
    let why = mac.worker.owner_here(h, &ask).await.unwrap_err();
    let away = "builder host-a is away: last seen ";
    assert!(why.to_string().starts_with(away), "{why}");
}
