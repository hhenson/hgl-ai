//! hgl-ai#6650: no request and no event reads the builds one by one.
use super::{
    faulty::{Fault, Faulty},
    *,
};
use hgl_ai_kit::Clock as _;

const BUILDS: usize = 8_000;

/// Fill the hub of `site` with builds, and let each call to it take 3 ms of `clock` from
/// then on, as from a Mac. A look at the held copy is no such call.
async fn far(site: &mut Site, clock: &ScriptedClock) {
    for n in 0..BUILDS {
        let id = format!("20261101-000000-{n:06x}");
        let r = record(&id, "pass");
        site.h.doc_create(&key(&id), r).await.unwrap();
    }
    let clock = clock.clone();
    site.h = Faulty::picked(&site.h, move |_, _, _| {
        clock.advance(chrono::Duration::milliseconds(3));
        Fault::No
    });
}

/// Ask for a piece and a log while the decision handler looks up the landing's builds.
/// Count the hub calls of both event delivery and the subsequent cleanup.
#[tokio::test(start_paused = true)]
async fn a_piece_and_a_log_behind_a_landing_wait_for_no_read_of_each_build() {
    let (memory, clock) = fleet();
    let mut site = Site::scripted(&memory, LINUX).await;
    let script = site.worker.lane.cfg.script.clone().unwrap();
    // The artifact stays in the queue, and its job waits before it looks at other builds.
    site.control("draining").await;
    log_fixture(&site.worker.lane.cfg.root, site.h.as_ref(), b"abcdef").await;
    ended_once((&memory, site.h.as_ref()), ("demo", 72)).await;
    had_place(site.h.as_ref(), LINUX, "demo", 72).await;
    far(&mut site, &clock).await;
    let mut service = site.serve().await;
    let inject = |event: Value| {
        let kind = event["env"]["kind"].as_str().unwrap().to_owned();
        memory
            .inject(&kind, serde_json::to_vec(&event).unwrap())
            .seq
    };
    let decision = |action: &str, about: Value, trigger: u64| {
        json!({"env":{"id":action,"kind":"evt.coordinator.decision","v":2,
            "time":"20261228T052000Z","sender":"coordinator","about":about},
        "body":{"trigger":trigger,"candidates":[],"state":"applied","to":null,"rule":"end",
            "action":action,"reason":"the task ended"}})
    };

    let began = clock.now();
    let (landing, id, _) = away::landing();
    let about = landing.env.about.as_ref().unwrap();
    let about = json!({"repo":"demo","issue":about.issue,"pr":about.pr,"head":about.head});
    let landed = inject(landing.to_json());
    let status = service
        .wait(|s| s.stuck.is_some() || s.handled.len() == 1)
        .await;
    assert_eq!(status.stuck, None);

    let look = memory.gate(&format!("newest:{PREFIX}"));
    inject(decision("landed", about, landed));
    tokio::select! {
        () = look.reached() => {}
        s = service.wait(|s| s.stuck.is_some() || s.handled.len() == 2) => {
            panic!("no look at the held copy: {:?} {:?}", s.stuck, s.handled)
        }
    }
    // The end of another task looks for its builds, and removes its place.
    let closed = inject(
        json!({"env":{"id":"issue-72","kind":"evt.forge.issue","v":1,
        "time":"20261228T051959Z","sender":"forge","about":{"repo":"demo"}},
        "body":{"kind":"issue-closed","number":72,"closed_at":"2026-12-28T05:19:58Z"}}),
    );
    let about = json!({"repo":"demo","issue":72});
    inject(decision("closed", about, closed));
    let op = memory.connect("operator");
    let release = async {
        let asked = |kind: &str| memory.stored().iter().any(|m| m.subject == kind);
        memory
            .until(|_| asked("req.builder.log") && asked("req.builder.artifact"))
            .await;
        look.open();
    };
    tokio::join!(reads_log_and_piece(&op, None), release);
    let status = service
        .wait(|s| s.stuck.is_some() || s.handled.len() == 4)
        .await;
    assert_eq!(status.stuck, None);
    let done = |(_, _, handled): &(_, _, Handled)| matches!(handled, Handled::Done);
    assert!(status.handled.iter().all(done), "{:?}", status.handled);

    // Site::serve starts only the inbox. Drive the owner's cleanup of both
    // tasks through the same metered hub before measuring the elapsed time.
    site.worker.remove_saved(site.h.as_ref()).await;

    // One read of each build alone takes 24 s.
    let took = clock.now() - began;
    assert!(took < chrono::Duration::seconds(1), "{took}");
    let build = get(site.h.as_ref(), &id).await.unwrap().value;
    assert_eq!(
        (&build["host"], &build["status"]),
        (&json!(LINUX), &json!("queued"))
    );
    // The landing's own place waits for its artifact.
    assert_eq!(script.tree.lock().unwrap().removed, ["host-a=demo=72"]);
    service.stop().await.unwrap();
    site.worker.quiesce();
    site.worker.drained().await;
}

/// The relay of a turn has no such stream.
#[tokio::test(start_paused = true)]
async fn a_command_reads_the_builds_in_one_stream_where_the_hub_has_it() {
    let (memory, _) = fleet();
    let h: Bus = Arc::new(memory.connect("builder.host-a"));
    for id in [FIRST, SECOND] {
        h.doc_create(&key(id), record(id, "pass")).await.unwrap();
    }
    let stream = Faulty::picked(&h, |call, _, _| match call {
        "get" | "keys" => Fault::Invalid,
        _ => Fault::No,
    });
    let turn = Faulty::in_turn(&h, |name| name.starts_with(PREFIX));
    for h in [stream, turn] {
        let rows = records(h.as_ref()).await.unwrap();
        let ids: Vec<_> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, [FIRST, SECOND]);
    }
}
