//! Deliver repeat requests through the kit, including its override record and ACK.
use super::*;
use hgl_ai_kit::{Hub, Running};
use std::sync::Arc;

use crate::cut;
mod askers;
mod builds;
mod converge;
mod errors;
mod hosts;
mod in_force;
mod lineage;
mod overrides;
mod packs;
mod planned;
mod progress;
mod rehearsals;
mod reopened;
mod replaced;
mod replay;
mod republished;
mod requests;
mod reserve;
mod resources;
mod scratch;
mod sdk;
mod stated;
mod stop;
mod unskip;

async fn pack(p: &Player) -> (Value, tokio::task::JoinHandle<()>) {
    pack_with(p, BTreeMap::new()).await
}

/// `own` holds files that one build has in place of the shared ones, by `BUILD:PATH`.
async fn pack_with(
    p: &Player,
    own: BTreeMap<String, Vec<u8>>,
) -> (Value, tokio::task::JoinHandle<()>) {
    let (built, files) = pack_files(p, own).await;
    (built, builder(p, files).await)
}

async fn pack_files(
    p: &Player,
    own: BTreeMap<String, Vec<u8>>,
) -> (Value, BTreeMap<String, Vec<u8>>) {
    let recipe = b"repo='demo'
unit='builder'
[[step]]
name='unit'
run='tests/check'
parser='cargo'
[[step]]
name='night'
on=['nightly']
run='tests/check'
parser='cargo'
";
    let files = BTreeMap::from([
        ("artifacts/pack/tests.toml".into(), recipe.to_vec()),
        (
            "artifacts/pack/tests/check".into(),
            b"#!/bin/sh\necho 'test unit ... ok'\n".to_vec(),
        ),
    ]);
    let mut built = fixture(p, "evt.builder.built.v1", "gate-task.json");
    let b = &mut built["body"];
    b["steps"] =
        json!([{"name":"pack","status":"pass","artifacts":files.keys().collect::<Vec<_>>()}]);
    b["platform"] = std::env::consts::OS.into();
    b["arch"] = std::env::consts::ARCH.into();
    p.connect("builder")
        .doc_create(
            &format!("doc.builder.build.{}", b["id"].as_str().unwrap()),
            build_doc(p, &built),
        )
        .await
        .unwrap();
    (built, files.into_iter().chain(own).collect())
}

async fn start(p: &Player, e: &Examples, dir: &Path) -> (Worker, Running) {
    start_on(p.connect("tester"), e, dir).await
}

async fn start_on(h: Arc<dyn Hub>, e: &Examples, dir: &Path) -> (Worker, Running) {
    let w = worker(dir);
    w.start(h.clone()).await.unwrap();
    let service = serve(h, e, &w).await;
    (w, service)
}

async fn serve(h: Arc<dyn Hub>, e: &Examples, w: &Worker) -> Running {
    Tester::service(h.clone())
        .boot(h.clock().now(), Some("test-a"))
        .started(h.clock().now())
        .start(Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone()))
        .await
        .unwrap()
}

async fn ask(p: &mut Player, service: &mut Running, contract: &str, request: &Value) -> Reply {
    let before = p.hub.replies().len();
    let place = p.give_raw(contract, request).unwrap();
    answer(p, service, request, before, place).await
}

async fn answer(
    p: &Player,
    service: &mut Running,
    request: &Value,
    before: usize,
    place: Place,
) -> Reply {
    let status = service.wait(|s| s.settled.contains(&place)).await;
    assert!(status.settled.contains(&place), "{status:?}");
    let replies = p.hub.replies();
    let mut answers = replies[before..]
        .iter()
        .filter(|(_, m)| m.body["id"] == request["env"]["id"]);
    let (inbox, reply) = answers.next().unwrap();
    assert_eq!(inbox, &request["env"]["reply"]);
    assert!(answers.next().is_none());
    Reply::of(&reply.body).unwrap().1
}

/// What `reply` to a done `fresh` has to be. With hgl-ai#5058 the kit names what was set
/// aside. Once that has landed, the next change here drops the empty reply (hgl-ai#7873).
fn fresh_done(reply: &Reply) -> Reply {
    match reply.value {
        Some(_) => Reply::value(json!({"set_aside": ["reuse"]})),
        None => Reply::done(),
    }
}

#[tokio::test]
async fn uncertain_fresh_reserves_the_id_until_the_leader_decides_the_replay() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    for (committed, second_cut) in [(true, false), (true, true), (false, false)] {
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let h = p.connect("tester");
        let cut = cut::Cut::new(h.clone());
        let (built, server) = pack(&p).await;
        let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
        deliver_build(&mut p, &mut service, &built).await;
        w.drained().await;
        let pass = events(&p, "evt.tester.verdict")[0].body.clone();
        assert_eq!(pass["status"], "pass");
        let mut ov = fixture(&p, "override.tester.v2", "fresh.json");
        ov["body"]["item"]["id"] = pass["id"].clone();
        let leader = format!("doc.tester.run.{}", pass["id"].as_str().unwrap());
        if !committed {
            p.hub.cut(&leader, 0);
        }
        let before = p.hub.replies().len();
        let place = p.give_raw("override.tester.v2", &ov).unwrap();
        cut.read_failed.notified().await;
        assert_eq!(
            h.doc_get(&leader).await.unwrap().unwrap().value["replaced"].is_object(),
            committed
        );
        assert!(events(&p, "evt.tester.override").is_empty());
        assert!(!service.status().settled.contains(&place));

        // Enter the same worker directly while the kit is handling fresh.
        let id = "20261218-164107-562718";
        let mut competing = fixture(&p, "req.tester.run.v1", "custom.json");
        competing["env"]["about"] = built["env"]["about"].clone();
        competing["body"]["repo"] = "demo".into();
        competing["body"]["build"] = pass["build"].clone();
        competing["body"]["id"] = id.into();
        competing["body"]["steps"] = json!(["unit"]);
        let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone());
        let ctx = Ctx {
            unit: "tester".into(),
            hub: h.clone(),
        };
        let request = message(&competing);
        let rejected = tester.request(&ctx, &request).await;
        assert_eq!(rejected, Reply::refused("replacement id reserved"));
        assert!(
            h.doc_get(&format!("doc.tester.run.{id}"))
                .await
                .unwrap()
                .is_none()
        );
        if second_cut {
            cut.fail_next_read(&leader);
            p.clock.advance(chrono::Duration::seconds(1));
            cut.read_failed.notified().await;
            assert!(events(&p, "evt.tester.override").is_empty());
            assert_eq!(tester.request(&ctx, &request).await, rejected);
            p.clock.advance(chrono::Duration::seconds(2));
        } else {
            p.clock.advance(chrono::Duration::seconds(1));
        }
        let reply = answer(&p, &mut service, &ov, before, place).await;
        assert_eq!(
            reply.state,
            if committed {
                State::Done
            } else {
                State::Refused
            }
        );
        assert_eq!(
            ask(&mut p, &mut service, "override.tester.v2", &ov).await,
            reply.repeated()
        );
        w.drained().await;
        let changes = events(&p, "evt.tester.override");
        assert_eq!(changes.len(), 1);
        let results = events(&p, "evt.tester.verdict");
        assert_eq!(results.len(), 1 + usize::from(committed));
        if committed {
            assert_eq!(changes[0].body["after"]["id"], id);
            assert_eq!(results[1].body["id"], id);
            assert_eq!(results[1].body["replaces"], pass["id"]);
            assert_eq!(results[1].body["status"], "pass");
            assert_eq!(events(&p, "req.builder.artifact").len(), 4);
        } else {
            assert_eq!(tester.request(&ctx, &request).await.state, State::Accepted);
            w.drained().await;
        }
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

/// A tester whose first gate build has passed.
struct Passed {
    e: Examples,
    manifest: UnitToml,
    p: Player,
    dir: tempfile::TempDir,
    h: Arc<dyn Hub>,
    built: Value,
    server: tokio::task::JoinHandle<()>,
    w: Worker,
    service: Running,
    /// The run with the verdict.
    first: Value,
}

impl Passed {
    async fn stop(mut self) {
        self.service.stop().await.unwrap();
        self.w.shutdown().await;
        self.server.abort();
        let errors = self.p.check_published(&self.manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

async fn passed_build() -> Passed {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let first = events(&p, "evt.tester.verdict")[0].body["id"].clone();
    Passed {
        e,
        manifest,
        p,
        dir,
        h,
        built,
        server,
        w,
        service,
        first,
    }
}

/// Hold the run of the gate build `built`, which is yet to be delivered, where it reads
/// the builder's record. The handler of the event reads that first, and goes on.
fn hold_run(p: &Player, built: &Value) -> hgl_ai_kit::hub::memory::Gate {
    let read = format!(
        "get:doc.builder.build.{}",
        built["body"]["id"].as_str().unwrap()
    );
    p.hub.gate(&read).open();
    p.hub.gate(&read)
}

/// Hold the first read of the builder's record of `built` once a run is recorded that `is`
/// holds for. The reads before that go on, however many there are. It counts from the call.
fn hold_read_after<F: Fn(&Value) -> bool>(
    p: &Player,
    built: &Value,
    is: F,
) -> impl Future<Output = hgl_ai_kit::hub::memory::Gate> + use<F> {
    let read = format!(
        "get:doc.builder.build.{}",
        built["body"]["id"].as_str().unwrap()
    );
    let (hub, h) = (p.hub.clone(), p.connect("tester"));
    let mut gate = hub.gate(&read);
    async move {
        loop {
            gate.reached().await;
            let runs = crate::service::records(h.as_ref()).await.unwrap();
            if runs.iter().any(&is) {
                return gate;
            }
            let next = hub.gate(&read);
            gate.open();
            gate = next;
        }
    }
}

async fn deliver_build(p: &mut Player, service: &mut Running, built: &Value) {
    deliver(p, service, "evt.builder.built.v1", built).await;
}

async fn deliver(p: &mut Player, service: &mut Running, contract: &str, event: &Value) {
    let place = p.give_raw(contract, event).unwrap();
    let status = service
        .wait(|s| s.handled.iter().any(|(at, _, _)| at == &place) || s.stuck.is_some())
        .await;
    assert_eq!(status.stuck, None);
    assert_eq!(status.handled.last().unwrap().2, Handled::Done);
}

#[tokio::test]
async fn packed_gate_needs_no_tree_and_keeps_logs_until_task_close() {
    let e = Examples::new();
    let p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx {
        unit: "tester".into(),
        hub: p.connect("tester"),
    };
    // The installer still writes `tree`. The tester starts with it and
    // never calls it, also at a restart and at task cleanup.
    let start = || async {
        let cfg = serde_json::from_value(json!({
            "host":"test-a", "root":dir.path(),
            "tree":dir.path().join("unavailable")
        }))
        .unwrap();
        let w = Worker::new(Lane::new(cfg).unwrap());
        w.start(ctx.hub.clone()).await.unwrap();
        let tester = Tester::new(Contracts::open(&e.roots()).unwrap(), w.clone());
        (w, tester)
    };
    let (built, server) = pack(&p).await;
    let (w, tester) = start().await;
    assert_eq!(tester.handle(&ctx, &message(&built)).await, Handled::Done);
    w.drained().await;
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
    assert_eq!(verdicts[0].body["status"], "pass");
    let id = verdicts[0].body["id"].as_str().unwrap();
    let index = dir.path().join("index").join(id);
    let run: std::path::PathBuf = serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
    assert!(run.join("work/artifacts/pack/tests/check").is_file());
    w.shutdown().await;
    drop(tester);
    server.abort();

    crate::lane::prune_logs(dir.path(), 0);
    let (w, tester) = start().await;
    let mut log = fixture(&p, "req.tester.log.v1", "step.json");
    log["body"]["id"] = id.into();
    log["body"]["step"] = "unit".into();
    let reply = tester.request(&ctx, &message(&log)).await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    let bytes = STANDARD
        .decode(reply.value.unwrap()["data"].as_str().unwrap())
        .unwrap();
    assert!(
        String::from_utf8(bytes)
            .unwrap()
            .contains("test unit ... ok")
    );
    let mut close = fixture(&p, "evt.coordinator.decision.v2", "assign.json");
    close["env"]["about"] = built["env"]["about"].clone();
    close["body"]["action"] = "closed".into();
    assert_eq!(tester.handle(&ctx, &message(&close)).await, Handled::Done);
    assert!(!run.exists());
    assert!(!index.exists());
    assert_eq!(
        tester.request(&ctx, &message(&log)).await,
        Reply::value(json!({"gone":"with-task","task":{"repo":"demo","issue":12}}))
    );
    w.shutdown().await;
}

#[tokio::test]
async fn committed_fresh_survives_failed_creation_in_service_and_recovery() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    for restart in [false, true] {
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let h = p.connect("tester");
        let (mut built, server) = pack(&p).await;
        let (mut w, mut service) = start(&p, &e, dir.path()).await;
        deliver_build(&mut p, &mut service, &built).await;
        w.drained().await;
        let pass = events(&p, "evt.tester.verdict")[0].body.clone();
        assert_eq!(pass["status"], "pass");
        let mut ov = fixture(&p, "override.tester.v2", "fresh.json");
        ov["body"]["item"]["id"] = pass["id"].clone();
        let leader = format!("doc.tester.run.{}", pass["id"].as_str().unwrap());
        let mut refused = ov.clone();
        refused["env"]["id"] = "before-leader-write".into();
        p.hub.cut(&leader, 0);
        let refusal = ask(&mut p, &mut service, "override.tester.v2", &refused).await;
        assert_eq!(refusal.state, State::Refused);
        assert!(h.doc_get(&leader).await.unwrap().unwrap().value["replaced"].is_null());
        let id = "20261218-164107-562718";
        let key = format!("doc.tester.run.{id}");
        p.hub.cut(&key, 0);
        let reply = ask(&mut p, &mut service, "override.tester.v2", &ov).await;
        assert_eq!(reply, fresh_done(&reply));
        let changes = events(&p, "evt.tester.override");
        assert_eq!(changes[1].body["after"]["id"], id);
        assert_eq!(
            h.doc_get(&leader).await.unwrap().unwrap().value["replacement"]["id"],
            id
        );
        assert!(h.doc_get(&key).await.unwrap().is_none());
        if restart {
            service.stop().await.unwrap();
            w.shutdown().await;
            p.hub.cut(&key, 0);
            (w, service) = start(&p, &e, dir.path()).await;
        }
        assert_eq!(
            ask(&mut p, &mut service, "override.tester.v2", &ov).await,
            reply.repeated()
        );
        assert_eq!(events(&p, "evt.tester.override").len(), 2);
        let mut other = ov.clone();
        other["env"]["id"] = "another-fresh".into();
        let rejected = ask(&mut p, &mut service, "override.tester.v2", &other).await;
        let why = rejected.reason.unwrap();
        assert!(why.starts_with("already replaced by "), "{why}");
        // No other request can take the committed id while create is pending.
        let mut collision = fixture(&p, "req.tester.run.v1", "custom-nightly.json");
        collision["body"]["repo"] = "demo".into();
        collision["body"]["build"] = pass["build"].clone();
        collision["body"]["id"] = id.into();
        let rejected = ask(&mut p, &mut service, "req.tester.run.v1", &collision).await;
        assert_eq!(rejected.reason.as_deref(), Some("replacement id reserved"));
        assert!(h.doc_get(&key).await.unwrap().is_none());
        built["env"]["id"] = "after-fresh".into();
        deliver_build(&mut p, &mut service, &built).await;
        let mut created = h.doc_watch(&key).await.unwrap();
        p.clock.advance(chrono::Duration::seconds(1));
        assert_eq!(created.next().await.unwrap().unwrap().value["id"], id);
        w.drained().await;
        let results = events(&p, "evt.tester.verdict");
        assert_eq!(results.len(), 3, "{results:?}");
        assert_eq!(
            results
                .iter()
                .filter(|v| v.body["replaces"] == pass["id"])
                .count(),
            1
        );
        let replacement = results.iter().find(|v| v.body["id"] == id).unwrap();
        assert_eq!(replacement.body["replaces"], pass["id"]);
        assert_eq!(replacement.body["status"], "pass");
        assert!(results.iter().any(|v| v.body["reused"]["from"] == id));
        assert_eq!(events(&p, "req.builder.artifact").len(), 4);
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test]
async fn renewed_again_returns_the_first_custom_run_after_ack_and_restart() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let original = requests::custom(&p, &built);
    let mut old = crate::plan::request(h.as_ref(), &lane(dir.path()), &message(&original))
        .await
        .unwrap();
    old["status"] = "not-run".into();
    old["reason"] = "ended".into();
    old["published"] = true.into();
    h.doc_create(
        &format!("doc.tester.run.{}", old["id"].as_str().unwrap()),
        old.clone(),
    )
    .await
    .unwrap();
    let mut req = fixture(&p, "req.tester.again.v1", "coordinator.json");
    req["body"]["id"] = old["id"].clone();
    req["env"]["until"] = "20261218T164601Z".into();
    let cut = cut::Cut::new(h.clone());
    let (w, mut service) = start_on(cut.clone(), &e, dir.path()).await;
    let binding = format!("doc.tester.again.{}", req["env"]["id"].as_str().unwrap());
    drop(cut.hold_create_reply(&binding));
    cut.fail_next_read(&binding);
    let place = p.give_raw("req.tester.again.v1", &req).unwrap();
    requests::interrupted(&mut service, &cut, &place).await;
    assert!(events(&p, "evt.tester.run").is_empty());
    // Unlike a definite conflict, a lost acknowledgement must still be
    // resolved at expiry. The first attempt to queue the run also fails.
    let key = "doc.tester.run.20261218-164107-5c9956";
    p.hub.cut(key, 0);
    p.clock.set(message(&req).env.until.unwrap());
    tokio::select! {
        _ = cut.create_failed.notified() => {}
        _ = service.wait(|s| s.settled.contains(&place)) => panic!("abandoned uncertain binding"),
    }
    assert!(h.doc_get(key).await.unwrap().is_none());
    assert!(!service.status().settled.contains(&place));
    p.clock.advance(chrono::Duration::seconds(1));
    let first = answer(&p, &mut service, &req, 0, place).await;
    assert_eq!(first.state, State::Accepted, "{first:?}");
    assert!(!first.repeated);
    assert_eq!(first.value, Some(json!({"id":"20261218-164107-5c9956"})));
    w.drained().await;
    req["env"]["time"] = "20261218T164108Z".into();
    req["env"]["until"] = "20261218T164608Z".into();
    req["env"]["reply"] = "_INBOX.coordinator.renewed".into();
    let repeated = first.repeated();
    assert_eq!(
        ask(&mut p, &mut service, "req.tester.again.v1", &req).await,
        repeated
    );
    service.stop().await.unwrap();
    w.shutdown().await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    req["env"]["time"] = "20261218T164109Z".into();
    req["env"]["reply"] = "_INBOX.coordinator.restart".into();
    assert_eq!(
        ask(&mut p, &mut service, "req.tester.again.v1", &req).await,
        repeated
    );
    w.drained().await;
    assert_eq!(events(&p, "evt.tester.run").len(), 2);
    assert_eq!(events(&p, "req.builder.artifact").len(), 2);
    let notes = events(&p, "note.test");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body["status"], "pass");
    assert_eq!(
        notes[0].env.about.as_ref().unwrap().ask.as_deref(),
        original["env"]["id"].as_str()
    );
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}
