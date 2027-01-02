//! Integration tests for overlapping tester handover (design/v3/tester-handover.md, hgl-ai#6191).
//! Runs on Linux and macOS with real `cap` subprocesses and FIFO gates (no sleeps).
use super::stated::{CHECK, GATE_RUN, Gate, another, run_of, runs_unit, until};
use super::*;
use crate::exec::launch::{RECOVERY, ResultProbe};
use crate::exec::record::{Container, Record};
use crate::service::Worker;
use futures::channel::mpsc::UnboundedSender;

const ROW: &str = "doc.tester.resources.test-a";
const LEASE: &str = "doc.tester.standby.test-a";

struct HandoverSlot {
    stop: UnboundedSender<()>,
    served: tokio::task::JoinHandle<anyhow::Result<hgl_ai_kit::command::Done>>,
}

impl HandoverSlot {
    fn stop(&self) {
        self.stop.unbounded_send(()).unwrap();
    }
    async fn end(self) {
        self.served.await.unwrap().unwrap();
    }
}

fn spawn_slot(
    h: Arc<dyn Hub>,
    root: &Path,
    resources: Value,
    pipes: Vec<std::path::PathBuf>,
    probe: Option<ResultProbe>,
) -> HandoverSlot {
    let cfg = json!({"host": "test-a", "root": root, "resources": resources});
    let cfg: crate::lane::Settings = serde_json::from_value(cfg).unwrap();
    let (stop, signals) = futures::channel::mpsc::unbounded();
    let served = tokio::spawn(crate::cli::serve_lane(h, cfg, signals, move |cfg| {
        let mut lane = Lane::new(cfg)?;
        lane.launcher.marks.extend(pipes);
        lane.launcher.before_result = probe;
        Ok(lane)
    }));
    HandoverSlot { stop, served }
}

async fn spawn_standby(
    h: &Arc<dyn Hub>,
    root: &Path,
    resources: Value,
    pipes: Vec<std::path::PathBuf>,
    probe: Option<ResultProbe>,
) -> HandoverSlot {
    let mut lease = h.doc_watch(LEASE).await.unwrap();
    let slot = spawn_slot(h.clone(), root, resources, pipes, probe);
    until(&mut lease, |r| r["standby_pid"].is_number()).await;
    slot
}

async fn task_build(p: &Player, built: &Value, id: &str, issue: u64) -> Value {
    let mut other = another(p, built, id, |b| {
        b["notify_parts"]["issue"] = issue.into();
    })
    .await;
    other["env"]["about"]["issue"] = issue.into();
    other
}

fn gated_program_with_line(gate: &Gate, line: &str) -> Vec<u8> {
    let text = String::from_utf8(gate.program.clone()).unwrap();
    text.replace("echo >&5\n", &format!("echo '{line}'\necho >&5\n"))
        .into_bytes()
}

/// Proposal test 1: hold a step across a roll. Observe another task start with two places
/// and wait with one. Read the old log. Exercise `cancel`, `end` and closure racing a
/// launch or pass.
#[tokio::test]
async fn handover_roll_places_log_and_end_races() {
    let e = Examples::new();

    // Part A: two places — second task starts while old step is held; read old log via new tester.
    {
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut gate1 = Gate::new();
        let recipe = "repo='demo'\n[[step]]\nname='unit'\nrun='tests/check'\n\
            parser='cargo'\nmemcap_gb=1\n";
        let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), recipe.into())]);
        let (built1, mut files) = pack_files(&p, own).await;
        let b1 = built1["body"]["id"].as_str().unwrap().to_owned();
        let b2 = "20261219-090503-ab12cd";
        let built2 = task_build(&p, &built1, b2, 2).await;
        files.insert(
            format!("{b1}:{CHECK}"),
            gated_program_with_line(&gate1, "old-step-output"),
        );
        let server = builder(&p, files).await;
        let h = p.connect("tester");
        let res = json!({"slots": 2, "concurrency": 1, "step_reserve_gib": 0});
        let old = spawn_slot(
            h.clone(),
            dir.path(),
            res.clone(),
            vec![gate1.pipes()],
            None,
        );

        let mut run1 = h
            .doc_watch(&format!("doc.tester.run.{GATE_RUN}"))
            .await
            .unwrap();
        p.give_raw("evt.builder.built.v1", &built1).unwrap();
        until(&mut run1, runs_unit).await;
        gate1
            .reached(until(&mut run1, |r| r["published"] == true))
            .await;

        let new = spawn_standby(&h, dir.path(), res, vec![gate1.pipes()], None).await;
        let mut row = h.doc_watch(ROW).await.unwrap();
        old.stop();
        until(&mut row, |r| r["draining"] == false && r["used"] == 1).await;

        // Second task starts and finishes while first is still held in old tester.
        p.give_raw("evt.builder.built.v1", &built2).unwrap();
        p.hub
            .until(|_| events(&p, "evt.tester.verdict").len() == 1)
            .await;
        assert_eq!(events(&p, "evt.tester.verdict")[0].body["build"], b2);
        assert!(!old.served.is_finished());

        // Read the old run's log through the new tester while old still holds it.
        let log = crate::cli::client(
            p.connect("operator").as_ref(),
            "log",
            &[GATE_RUN.into(), "--step".into(), "unit".into()],
            None,
        )
        .await
        .unwrap();
        assert!(log.text.contains("old-step-output"), "{}", log.text);

        gate1.open();
        old.end().await;
        p.hub
            .until(|_| events(&p, "evt.tester.verdict").len() == 2)
            .await;
        new.stop();
        new.end().await;
        assert!(events(&p, "evt.tester.not_run").is_empty());
        server.abort();
    }

    // Part B: one place — second task waits until old run finishes.
    {
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut gate1 = Gate::new();
        let recipe = "repo='demo'\n[[step]]\nname='unit'\nrun='tests/check'\n\
            parser='cargo'\nmemcap_gb=1\n";
        let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), recipe.into())]);
        let (built1, mut files) = pack_files(&p, own).await;
        let b1 = built1["body"]["id"].as_str().unwrap().to_owned();
        let b2 = "20261219-090504-ab12cd";
        let built2 = task_build(&p, &built1, b2, 2).await;
        files.insert(format!("{b1}:{CHECK}"), gate1.program.clone());
        let server = builder(&p, files).await;
        let h = p.connect("tester");
        let res = json!({"slots": 1, "short_slots": 0, "concurrency": 1, "step_reserve_gib": 0});
        let old = spawn_slot(
            h.clone(),
            dir.path(),
            res.clone(),
            vec![gate1.pipes()],
            None,
        );

        let mut run1 = h
            .doc_watch(&format!("doc.tester.run.{GATE_RUN}"))
            .await
            .unwrap();
        p.give_raw("evt.builder.built.v1", &built1).unwrap();
        until(&mut run1, runs_unit).await;
        gate1
            .reached(until(&mut run1, |r| r["published"] == true))
            .await;

        let new = spawn_standby(&h, dir.path(), res, vec![gate1.pipes()], None).await;
        let mut row = h.doc_watch(ROW).await.unwrap();
        old.stop();
        until(&mut row, |r| r["draining"] == false && r["used"] == 1).await;

        p.give_raw("evt.builder.built.v1", &built2).unwrap();
        until(&mut row, |r| r["waiting"] == 1).await;
        let run2_key = run_of(h.as_ref(), &json!(b2)).await;
        assert_eq!(
            h.doc_get(&run2_key).await.unwrap().unwrap().value["status"],
            "queued"
        );
        assert!(events(&p, "evt.tester.verdict").is_empty());

        gate1.open();
        old.end().await;
        p.hub
            .until(|_| events(&p, "evt.tester.verdict").len() == 2)
            .await;
        new.stop();
        new.end().await;
        assert!(events(&p, "evt.tester.not_run").is_empty());
        server.abort();
    }

    // Part C: cancel, override end, and closure racing a second-step launch or final pass.
    for kind in ["cancel", "end", "closure"] {
        for race_pass in [false, true] {
            let mut p = Player::new(&e.roots()).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let mut gate1 = Gate::new();
            let mark_dir = tempfile::tempdir().unwrap();
            let step2_mark = mark_dir.path().join("step2-ran");
            let recipe = "repo='demo'\n\
                [[step]]\nname='first'\nrun='tests/check'\nparser='cargo'\nmemcap_gb=1\n\
                [[step]]\nname='second'\nneeds=['step:first']\nrun='tests/second'\nparser='cargo'\nmemcap_gb=1\n";
            let step2_script = format!(
                "#!/bin/sh\necho ran >'{}'\necho 'test second ... ok'\n",
                step2_mark.display()
            );
            let own = BTreeMap::from([
                ("artifacts/pack/tests.toml".into(), recipe.into()),
                (
                    "artifacts/pack/tests/second".into(),
                    step2_script.into_bytes(),
                ),
            ]);
            let (built1, mut files) = pack_files(&p, own).await;
            let b1 = built1["body"]["id"].as_str().unwrap().to_owned();
            files.insert(format!("{b1}:{CHECK}"), gate1.program.clone());
            let server = builder(&p, files).await;
            let h = p.connect("tester");
            let res = json!({"slots": 2, "concurrency": 1, "step_reserve_gib": 0});
            let pipes = vec![gate1.pipes(), mark_dir.path().to_path_buf()];
            let old = spawn_slot(h.clone(), dir.path(), res.clone(), pipes.clone(), None);

            let run1_key = format!("doc.tester.run.{GATE_RUN}");
            let mut run1 = h.doc_watch(&run1_key).await.unwrap();
            p.give_raw("evt.builder.built.v1", &built1).unwrap();
            until(&mut run1, runs_unit).await;
            gate1
                .reached(until(&mut run1, |r| r["published"] == true))
                .await;

            let new = spawn_standby(&h, dir.path(), res, pipes, None).await;
            let mut row = h.doc_watch(ROW).await.unwrap();
            old.stop();
            until(&mut row, |r| r["draining"] == false && r["used"] == 1).await;

            let trigger = |p: &Player| {
                let b1 = b1.clone();
                let kind = kind;
                async move {
                    match kind {
                        "cancel" => {
                            let reason = format!("ended: replaced by {}", "a".repeat(40));
                            let lander = p.connect("lander");
                            lander
                                .doc_create(
                                    &format!("doc.lander.cancel.{b1}"),
                                    json!({"id": b1, "reason": reason}),
                                )
                                .await
                                .unwrap();
                            let mut m = fixture(p, "req.tester.cancel.v1", "replaced.json");
                            m["body"] = json!({"id": GATE_RUN, "reason": reason});
                            p.give_raw("req.tester.cancel.v1", &m).unwrap();
                        }
                        "end" => {
                            let mut ov = fixture(p, "override.tester.v2", "end.json");
                            ov["body"]["item"]["id"] = GATE_RUN.into();
                            p.give_raw("override.tester.v2", &ov).unwrap();
                        }
                        "closure" => {
                            let mut close =
                                fixture(p, "evt.coordinator.decision.v2", "assign.json");
                            close["env"]["about"] = built1["env"]["about"].clone();
                            close["body"]["action"] = "closed".into();
                            p.give_raw("evt.coordinator.decision.v2", &close).unwrap();
                        }
                        _ => unreachable!(),
                    }
                }
            };

            if race_pass {
                // Let both steps finish and race the end against the final pass commit.
                let pass_put = p.hub.gate(&format!("put:{run1_key}"));
                gate1.open();
                // Wait until step2 finishes (step1 progress writes also put the run doc).
                loop {
                    pass_put.reached().await;
                    if step2_mark.exists() {
                        break;
                    }
                    pass_put.open();
                }
                trigger(&p).await;
                pass_put.open();
                old.end().await;
                let ended = until(&mut run1, |r| r["published"] == true).await;
                assert!(
                    matches!(ended["status"].as_str(), Some("pass" | "not-run")),
                    "{kind} race_pass: {ended}"
                );
                assert_eq!(
                    events(&p, "evt.tester.verdict").len() + events(&p, "evt.tester.not_run").len(),
                    1,
                    "{kind} race_pass must settle once"
                );
            } else {
                // Race the end against step2 launch while step1 is held at gate1.
                trigger(&p).await;
                until(&mut run1, |r| !r["ending"].is_null()).await;
                gate1.open();
                old.end().await;
                let ended = until(&mut run1, |r| r["published"] == true).await;
                assert_eq!(ended["status"], "not-run", "{kind}: {ended}");
                assert_eq!(ended["not_run_cause"], "ended", "{kind}: {ended}");
                assert!(!step2_mark.exists(), "{kind}: step2 must not launch");
                assert_eq!(events(&p, "evt.tester.verdict").len(), 0);
                assert_eq!(events(&p, "evt.tester.not_run").len(), 1);
            }
            new.stop();
            new.end().await;
            server.abort();
        }
    }
}

/// Proposal test 2: with two places, hold one run in each of two testers and roll again.
/// The third tester waits until either run releases its place.
#[tokio::test]
async fn handover_three_testers_with_two_places() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut gate1 = Gate::new();
    let mut gate2 = Gate::new();
    let recipe = "repo='demo'\n[[step]]\nname='unit'\nrun='tests/check'\n\
        parser='cargo'\nmemcap_gb=1\n";
    let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), recipe.into())]);
    let (built1, mut files) = pack_files(&p, own).await;
    let b1 = built1["body"]["id"].as_str().unwrap().to_owned();
    let b2 = "20261219-090510-ab12cd";
    let b3 = "20261219-090511-ab12cd";
    let built2 = task_build(&p, &built1, b2, 2).await;
    let built3 = task_build(&p, &built1, b3, 3).await;
    files.insert(format!("{b1}:{CHECK}"), gate1.program.clone());
    files.insert(format!("{b2}:{CHECK}"), gate2.program.clone());
    let server = builder(&p, files).await;
    let h = p.connect("tester");
    let res = json!({"slots": 2, "concurrency": 1, "step_reserve_gib": 0});
    let pipes = vec![gate1.pipes(), gate2.pipes()];

    // Tester 1 starts Build 1 and holds it at gate1.
    let t1 = spawn_slot(h.clone(), dir.path(), res.clone(), pipes.clone(), None);
    let mut run1 = h
        .doc_watch(&format!("doc.tester.run.{GATE_RUN}"))
        .await
        .unwrap();
    p.give_raw("evt.builder.built.v1", &built1).unwrap();
    until(&mut run1, runs_unit).await;
    gate1
        .reached(until(&mut run1, |r| r["published"] == true))
        .await;

    // Roll to Tester 2; Tester 2 starts Build 2 and holds it at gate2.
    let t2 = spawn_standby(&h, dir.path(), res.clone(), pipes.clone(), None).await;
    let mut row = h.doc_watch(ROW).await.unwrap();
    t1.stop();
    until(&mut row, |r| r["draining"] == false && r["used"] == 1).await;

    p.give_raw("evt.builder.built.v1", &built2).unwrap();
    until(&mut row, |r| r["used"] == 2).await;
    let run2_key = run_of(h.as_ref(), &json!(b2)).await;
    let mut run2 = h.doc_watch(&run2_key).await.unwrap();
    gate2
        .reached(until(&mut run2, |r| r["published"] == true))
        .await;

    // Roll again to Tester 3 while Tester 1 and Tester 2 each hold one of the two places.
    let t3 = spawn_standby(&h, dir.path(), res, pipes, None).await;
    t2.stop();
    until(&mut row, |r| r["draining"] == false && r["used"] == 2).await;

    // Build 3 arrives at Tester 3 and must wait until either run releases its place.
    p.give_raw("evt.builder.built.v1", &built3).unwrap();
    until(&mut row, |r| r["waiting"] == 1).await;
    let run3_key = run_of(h.as_ref(), &json!(b3)).await;
    assert_eq!(
        h.doc_get(&run3_key).await.unwrap().unwrap().value["status"],
        "queued"
    );
    assert!(events(&p, "evt.tester.verdict").is_empty());

    // Release Tester 1's run: Tester 3 immediately starts and finishes Build 3 while Tester 2 still runs.
    gate1.open();
    t1.end().await;
    p.hub
        .until(|_| events(&p, "evt.tester.verdict").len() == 2)
        .await;
    let run3_done = h.doc_get(&run3_key).await.unwrap().unwrap().value;
    assert_eq!(run3_done["status"], "pass", "{run3_done}");
    assert!(!t2.served.is_finished());

    gate2.open();
    t2.end().await;
    p.hub
        .until(|_| events(&p, "evt.tester.verdict").len() == 3)
        .await;
    t3.stop();
    t3.end().await;
    assert!(events(&p, "evt.tester.not_run").is_empty());
    server.abort();
}

/// Proposal test 3: with both testers alive, reject a cap result on a status mismatch.
/// Verify recovery from the saved result before `Live` is released, without a restart.
/// With no proof, check both health reports and that new launches stay blocked.
#[tokio::test]
async fn handover_cap_status_mismatch_recovers_and_unproven_blocks_both() {
    let e = Examples::new();

    // Part A: status mismatch with a valid saved cap result recovers before Live is released.
    {
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut gate1 = Gate::new();
        let mut gate2 = Gate::new();
        let recipe = "repo='demo'\n[[step]]\nname='unit'\nrun='tests/check'\n\
            parser='cargo'\nmemcap_gb=1\n";
        let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), recipe.into())]);
        let (built1, mut files) = pack_files(&p, own).await;
        let b1 = built1["body"]["id"].as_str().unwrap().to_owned();
        let b2 = "20261219-090520-ab12cd";
        let b3 = "20261219-090521-ab12cd";
        let built2 = task_build(&p, &built1, b2, 2).await;
        let built3 = task_build(&p, &built1, b3, 3).await;
        files.insert(format!("{b1}:{CHECK}"), gate1.program.clone());
        files.insert(format!("{b2}:{CHECK}"), gate2.program.clone());
        let server = builder(&p, files).await;
        let h = p.connect("tester");
        let res = json!({"slots": 2, "concurrency": 1, "step_reserve_gib": 0});
        let pipes = vec![gate1.pipes(), gate2.pipes()];

        let mismatch: ResultProbe = Arc::new(|file| {
            use std::io::{Seek, Write};
            let mut f = file.try_clone().unwrap();
            f.set_len(0).unwrap();
            f.seek(std::io::SeekFrom::Start(0)).unwrap();
            f.write_all(
                b"{\"cap\":\"result\",\"status\":99,\"command_status\":99,\
                  \"memory_limit\":false,\"time_limit\":false,\"stopped\":false,\
                  \"peak_bytes\":67108864}\n",
            )
            .unwrap();
        });

        let old = spawn_slot(
            h.clone(),
            dir.path(),
            res.clone(),
            pipes.clone(),
            Some(mismatch),
        );
        let run1_key = format!("doc.tester.run.{GATE_RUN}");
        let mut run1 = h.doc_watch(&run1_key).await.unwrap();
        p.give_raw("evt.builder.built.v1", &built1).unwrap();
        until(&mut run1, runs_unit).await;
        gate1
            .reached(until(&mut run1, |r| r["published"] == true))
            .await;

        let new = spawn_standby(&h, dir.path(), res, pipes, None).await;
        let mut row = h.doc_watch(ROW).await.unwrap();
        old.stop();
        until(&mut row, |r| r["draining"] == false && r["used"] == 1).await;

        // Keep new tester alive with Build 2 while Build 1 rejects its cap result.
        p.give_raw("evt.builder.built.v1", &built2).unwrap();
        until(&mut row, |r| r["used"] == 2).await;
        let run2_key = run_of(h.as_ref(), &json!(b2)).await;
        let mut run2 = h.doc_watch(&run2_key).await.unwrap();
        gate2
            .reached(until(&mut run2, |r| r["published"] == true))
            .await;

        // Hold final not_run publication to prove recovery cleared records before Live dropped.
        let pub_gate = p.hub.gate("publish:evt.tester.not_run");
        gate1.open();
        until(&mut run1, |r| r["status"] == "not-run").await;

        // Advance hub clock so active tester recovers the saved cap result and owner retries.
        let observer = crate::live::Live::new(&dir.path().join("logs"));
        let records = crate::exec::record::Records::new(dir.path().join("records"));
        p.clock.advance(chrono::Duration::seconds(1));
        pub_gate.reached().await;
        assert!(
            observer.others().unwrap().runs.contains_key(GATE_RUN),
            "Live must still be held when recovery unblocks publication"
        );
        assert!(
            records.dead().unwrap().is_empty(),
            "recovery must have cleared the cap record from the saved result"
        );
        pub_gate.open();
        old.end().await;
        let done1 = until(&mut run1, |r| r["published"] == true).await;
        assert_eq!(done1["freed"], true, "{done1}");

        // Without restarting the new tester, Build 2 and Build 3 both pass.
        gate2.open();
        p.give_raw("evt.builder.built.v1", &built3).unwrap();
        p.hub
            .until(|_| events(&p, "evt.tester.verdict").len() == 2)
            .await;
        new.stop();
        new.end().await;
        server.abort();
    }

    // Part B: with no proof, all live testers report restart in health and block new launches.
    {
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut gate1 = Gate::new();
        let recipe = "repo='demo'\n[[step]]\nname='unit'\nrun='tests/check'\n\
            parser='cargo'\nmemcap_gb=1\n";
        let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), recipe.into())]);
        let (built1, mut files) = pack_files(&p, own).await;
        let b1 = built1["body"]["id"].as_str().unwrap().to_owned();
        let b2 = "20261219-090522-ab12cd";
        let built2 = task_build(&p, &built1, b2, 2).await;
        files.insert(format!("{b1}:{CHECK}"), gate1.program.clone());
        let server = builder(&p, files).await;
        let h = p.connect("tester");
        let res = json!({"slots": 2, "concurrency": 1, "step_reserve_gib": 0});
        let pipes = vec![gate1.pipes()];

        let no_proof: ResultProbe = Arc::new(|file| {
            file.set_len(0).unwrap();
        });

        let old = spawn_slot(
            h.clone(),
            dir.path(),
            res.clone(),
            pipes.clone(),
            Some(no_proof),
        );
        let run1_key = format!("doc.tester.run.{GATE_RUN}");
        let mut run1 = h.doc_watch(&run1_key).await.unwrap();
        p.give_raw("evt.builder.built.v1", &built1).unwrap();
        until(&mut run1, runs_unit).await;
        gate1
            .reached(until(&mut run1, |r| r["published"] == true))
            .await;

        let new = spawn_standby(&h, dir.path(), res.clone(), pipes.clone(), None).await;
        let mut row = h.doc_watch(ROW).await.unwrap();
        old.stop();
        until(&mut row, |r| r["draining"] == false && r["used"] == 1).await;

        // Start a third standby so two testers answer req.tester.health concurrently.
        let standby = spawn_standby(&h, dir.path(), res, pipes, None).await;

        gate1.open();
        until(&mut run1, |r| r["status"] == "not-run").await;
        p.clock.advance(chrono::Duration::seconds(1));

        // Query health until we have seen both live responders (active + standby) warn restart.
        let operator = p.connect("operator");
        let mut seen = BTreeMap::<String, Value>::new();
        while seen.len() < 2 {
            let until_at = h.clock().now() + chrono::Duration::minutes(1);
            let ask = hgl_ai_kit::Draft::new("req.tester.health", json!({}));
            if let hgl_ai_kit::Answer::Reply(reply) = operator.request(ask, until_at).await.unwrap()
            {
                let value = reply.body["value"].clone();
                if let Some(id) = value["id"].as_str() {
                    let checks = value["checks"].as_array().unwrap();
                    if checks.iter().any(|c| {
                        c["name"] == "cap recovery"
                            && c["fix"].as_str().is_some_and(|f| f.contains("restart"))
                    }) {
                        seen.insert(id.to_owned(), value);
                    }
                }
            }
        }
        assert!(
            seen.values().any(|v| {
                v["checks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c["name"] == "standby")
            }),
            "standby must also report cap recovery: {seen:?}"
        );
        assert!(
            seen.values().any(|v| {
                v["checks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|c| c["name"] != "standby")
            }),
            "active tester must report cap recovery: {seen:?}"
        );

        // New launches stay blocked and Run 1 retains its claim.
        p.give_raw("evt.builder.built.v1", &built2).unwrap();
        until(&mut row, |r| r["waiting"] == 1).await;
        let run2_key = run_of(h.as_ref(), &json!(b2)).await;
        assert_eq!(
            h.doc_get(&run2_key).await.unwrap().unwrap().value["status"],
            "queued"
        );
        let run1_now = h.doc_get(&run1_key).await.unwrap().unwrap().value;
        assert_ne!(run1_now["freed"], true);
        assert_ne!(run1_now["published"], true);
        assert!(events(&p, "evt.tester.verdict").is_empty());

        // Second signal ends the draining old tester so the test cleans up.
        standby.stop();
        standby.end().await;
        new.stop();
        new.end().await;
        old.stop();
        old.end().await;
        server.abort();
    }
}

/// Proposal test 4: kill each tester in turn. Neither can launch past an unproven exit.
/// After recovery the surviving run finishes once and the dead one's place returns.
#[tokio::test]
async fn handover_kill_each_tester_in_turn() {
    let e = Examples::new();

    // Direction 1: kill the old tester while the new tester survives.
    {
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut gate_new = Gate::new();
        let recipe = "repo='demo'\n[[step]]\nname='unit'\nrun='tests/check'\n\
            parser='cargo'\nmemcap_gb=1\n";
        let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), recipe.into())]);
        let (built_dead, mut files) = pack_files(&p, own).await;
        let b_surv = "20261219-090530-ab12cd";
        let b_next = "20261219-090531-ab12cd";
        let built_surv = task_build(&p, &built_dead, b_surv, 2).await;
        let built_next = task_build(&p, &built_dead, b_next, 3).await;
        files.insert(format!("{b_surv}:{CHECK}"), gate_new.program.clone());
        let server = builder(&p, files).await;
        let h = p.connect("tester");
        let res = json!({"slots": 2, "concurrency": 1, "step_reserve_gib": 0});

        // Old tester holds GATE_RUN (Live + a real cap record with valid proof).
        let old_cfg: crate::lane::Settings =
            serde_json::from_value(json!({"host":"test-a","root":dir.path(),"resources":res}))
                .unwrap();
        let old_lane = Lane::new(old_cfg).unwrap();
        let mut dead_run = fixture(&p, "doc.tester.run.v2", "ready-worker.json");
        dead_run["id"] = GATE_RUN.into();
        dead_run["host"] = "test-a".into();
        dead_run["status"] = "running".into();
        dead_run["taking"] = true.into();
        dead_run["sent_start"] = true.into();
        dead_run["published"] = false.into();
        dead_run["about"] = json!({"repo":"demo","issue":1});
        old_lane.take(&dead_run).unwrap();
        h.doc_create(&format!("doc.tester.run.{GATE_RUN}"), dead_run)
            .await
            .unwrap();
        let _old_live = old_lane.live.register(GATE_RUN, 1).unwrap();
        let nonce = crate::exec::launch::new_nonce().unwrap();
        let old_rec = old_lane
            .launcher
            .records()
            .unwrap()
            .create(Record {
                nonce,
                what: "step".into(),
                owner: std::process::id(),
                container: Container::Cap { pid: 1, leader: 1 },
                roots: vec![],
                boot: hgl_ai_kit::way::boot_id(),
            })
            .unwrap();
        std::fs::write(
            old_rec.evidence(),
            b"{\"cap\":\"result\",\"status\":143,\"command_status\":143,\
              \"memory_limit\":false,\"time_limit\":false,\"stopped\":true}\n",
        )
        .unwrap();

        // New tester takes over beside old_live and runs b_surv in the second place.
        let new = spawn_slot(h.clone(), dir.path(), res, vec![gate_new.pipes()], None);
        let mut row = h.doc_watch(ROW).await.unwrap();
        p.give_raw("evt.builder.built.v1", &built_surv).unwrap();
        until(&mut row, |r| r["used"] == 2).await;
        let surv_key = run_of(h.as_ref(), &json!(b_surv)).await;
        let mut surv_run = h.doc_watch(&surv_key).await.unwrap();
        gate_new
            .reached(until(&mut surv_run, |r| r["published"] == true))
            .await;

        // Third build waits because both places are occupied.
        p.give_raw("evt.builder.built.v1", &built_next).unwrap();
        until(&mut row, |r| r["waiting"] == 1).await;

        // Kill old tester (lose Live without clean release and drop its record lock).
        drop(old_rec);
        drop(_old_live);

        // New tester recovers the dead run and returns its place: b_next starts and passes.
        let mut dead_watch = h
            .doc_watch(&format!("doc.tester.run.{GATE_RUN}"))
            .await
            .unwrap();
        let dead_ended = until(&mut dead_watch, |r| r["published"] == true).await;
        assert_eq!(dead_ended["status"], "not-run");
        assert_eq!(dead_ended["reason"], "tester restarted");
        p.hub
            .until(|_| events(&p, "evt.tester.verdict").len() == 1)
            .await;
        assert_eq!(events(&p, "evt.tester.verdict")[0].body["build"], b_next);

        // Surviving run finishes once.
        gate_new.open();
        p.hub
            .until(|_| events(&p, "evt.tester.verdict").len() == 2)
            .await;
        assert_eq!(
            events(&p, "evt.tester.verdict")
                .iter()
                .filter(|m| m.body["build"] == b_surv)
                .count(),
            1
        );
        new.stop();
        new.end().await;
        server.abort();
    }

    // Direction 2: kill the new tester while the old tester survives, including unproven exit check.
    {
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut gate_old = Gate::new();
        let recipe = "repo='demo'\n\
            [[step]]\nname='first'\nrun='tests/check'\nparser='cargo'\nmemcap_gb=1\n\
            [[step]]\nname='second'\nneeds=['step:first']\nrun='tests/second'\nparser='cargo'\nmemcap_gb=1\n";
        let own = BTreeMap::from([
            ("artifacts/pack/tests.toml".into(), recipe.into()),
            (
                "artifacts/pack/tests/second".into(),
                b"#!/bin/sh\necho 'test second ... ok'\n".to_vec(),
            ),
        ]);
        let (built_old, mut files) = pack_files(&p, own).await;
        let b_old = built_old["body"]["id"].as_str().unwrap().to_owned();
        let b_next = "20261219-090532-ab12cd";
        let built_next = task_build(&p, &built_old, b_next, 3).await;
        files.insert(format!("{b_old}:{CHECK}"), gate_old.program.clone());
        let server = builder(&p, files).await;
        let h = p.connect("tester");
        let res = json!({"slots": 2, "concurrency": 1, "step_reserve_gib": 0});

        // Old tester holds b_old at gate_old, hands over to a second tester that then dies.
        let old = spawn_slot(
            h.clone(),
            dir.path(),
            res.clone(),
            vec![gate_old.pipes()],
            None,
        );
        let run_old_key = format!("doc.tester.run.{GATE_RUN}");
        let mut run_old = h.doc_watch(&run_old_key).await.unwrap();
        p.give_raw("evt.builder.built.v1", &built_old).unwrap();
        until(&mut run_old, runs_unit).await;
        gate_old
            .reached(until(&mut run_old, |r| r["published"] == true))
            .await;

        let killed = spawn_standby(&h, dir.path(), res.clone(), vec![gate_old.pipes()], None).await;
        let mut row = h.doc_watch(ROW).await.unwrap();
        old.stop();
        until(&mut row, |r| r["draining"] == false && r["used"] == 1).await;

        // Stop the second slot to simulate its death, leaving a dead run and unproven record.
        killed.stop();
        killed.end().await;

        let dead_id = "20261219-101509-dead01";
        let mut dead_run = fixture(&p, "doc.tester.run.v2", "ready-worker.json");
        dead_run["id"] = dead_id.into();
        dead_run["host"] = "test-a".into();
        dead_run["status"] = "running".into();
        dead_run["taking"] = true.into();
        dead_run["sent_start"] = true.into();
        dead_run["published"] = false.into();
        dead_run["about"] = json!({"repo":"demo","issue":2});
        h.doc_create(&format!("doc.tester.run.{dead_id}"), dead_run)
            .await
            .unwrap();
        let records = crate::exec::record::Records::new(dir.path().join("records"));
        let bad_nonce = crate::exec::launch::new_nonce().unwrap();
        let bad_rec = records
            .create(Record {
                nonce: bad_nonce,
                what: "step".into(),
                owner: std::process::id(),
                container: Container::Cap { pid: 1, leader: 1 },
                roots: vec![],
                boot: hgl_ai_kit::way::boot_id(),
            })
            .unwrap();
        let bad_cap = bad_rec.evidence();
        std::fs::write(&bad_cap, b"").unwrap();
        drop(bad_rec);

        // Neither a replacement tester nor the surviving old tester can launch past the unproven exit.
        let cfg: crate::lane::Settings =
            serde_json::from_value(json!({"host":"test-a","root":dir.path(),"resources":res}))
                .unwrap();
        let check_worker = Worker::new(Lane::new(cfg.clone()).unwrap());
        let err = check_worker.start(h.clone()).await.unwrap_err().to_string();
        assert!(err.contains(RECOVERY), "{err}");
        assert!(
            Lane::new(cfg).unwrap().launcher.health_why().is_some(),
            "health must reflect unproven exit"
        );

        // Provide a valid cap proof (as after cap exits cleanly), then start replacement tester.
        std::fs::write(
            &bad_cap,
            b"{\"cap\":\"result\",\"status\":143,\"command_status\":143,\
              \"memory_limit\":false,\"time_limit\":false,\"stopped\":true}\n",
        )
        .unwrap();
        let replacement = spawn_slot(h.clone(), dir.path(), res, vec![gate_old.pipes()], None);
        let mut dead_watch = h
            .doc_watch(&format!("doc.tester.run.{dead_id}"))
            .await
            .unwrap();
        let dead_ended = until(&mut dead_watch, |r| r["published"] == true).await;
        assert_eq!(dead_ended["status"], "not-run");
        assert_eq!(dead_ended["reason"], "tester restarted");

        // Dead run's place returned: b_next starts and passes while old tester's run still runs.
        p.give_raw("evt.builder.built.v1", &built_next).unwrap();
        p.hub
            .until(|_| events(&p, "evt.tester.verdict").len() == 1)
            .await;
        assert_eq!(events(&p, "evt.tester.verdict")[0].body["build"], b_next);

        // Surviving old tester finishes step1 + step2 and publishes its verdict once.
        gate_old.open();
        old.end().await;
        p.hub
            .until(|_| events(&p, "evt.tester.verdict").len() == 2)
            .await;
        assert_eq!(
            events(&p, "evt.tester.verdict")
                .iter()
                .filter(|m| m.body["build"] == b_old)
                .count(),
            1
        );
        replacement.stop();
        replacement.end().await;
        server.abort();
    }
}
