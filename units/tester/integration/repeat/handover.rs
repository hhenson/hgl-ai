//! Integration tests for overlapping tester handover (design/v3/tester-handover.md, hgl-ai#6191).
//! Runs on Linux and macOS with real `cap` subprocesses and FIFO gates (no sleeps).
use super::stated::{CHECK, GATE_RUN, Gate, run_of, runs_unit, until};
use super::*;
use crate::exec::launch::{RECOVERY, ResultProbe};
use crate::exec::record::{Container, Held as RecordHeld, Record, Records};
use crate::service::Worker;
use futures::channel::mpsc::UnboundedSender;

const ROW: &str = "doc.tester.resources.test-a";
const LEASE: &str = "doc.tester.standby.test-a";
const ONE_STEP: &str = "repo='demo'\n[[step]]\nname='unit'\nrun='tests/check'\n\
    parser='cargo'\nmemcap_gb=1\n";
const TWO_STEPS: &str = "repo='demo'\n\
    [[step]]\nname='first'\nrun='tests/check'\nparser='cargo'\nmemcap_gb=1\n\
    [[step]]\nname='second'\nneeds=['step:first']\nrun='tests/second'\nparser='cargo'\nmemcap_gb=1\n";

struct HandoverSlot {
    stop: UnboundedSender<()>,
    served: tokio::task::JoinHandle<anyhow::Result<hgl_ai_kit::command::Done>>,
    looks: tokio::sync::oneshot::Receiver<tokio::sync::watch::Receiver<u64>>,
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
    let (send_looks, looks) = tokio::sync::oneshot::channel();
    let served = tokio::spawn(crate::cli::serve_lane(h, cfg, signals, move |cfg| {
        let mut lane = Lane::new(cfg)?;
        lane.launcher.marks.extend(pipes);
        lane.launcher.before_result = probe;
        let _ = send_looks.send(lane.launcher.fenced.looks());
        Ok(lane)
    }));
    HandoverSlot {
        stop,
        served,
        looks,
    }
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

/// Stop `old`, wait until `new` clears its standby lease, publishes its own non-draining
/// resource row with `expected_used`, and finishes its initial command-recovery look.
async fn roll_to(
    h: &Arc<dyn Hub>,
    old: &HandoverSlot,
    new: &mut HandoverSlot,
    expected_used: u64,
) -> tokio::sync::watch::Receiver<u64> {
    let before = h.doc_get(ROW).await.unwrap().unwrap().revision;
    let mut lease = h.doc_watch(LEASE).await.unwrap();
    let mut row = h.doc_watch(ROW).await.unwrap();
    old.stop();
    while !lease.next().await.unwrap().unwrap().is_deleted() {}
    loop {
        let doc = row.next().await.unwrap().unwrap();
        if doc.revision > before
            && doc.value["draining"] == false
            && doc.value["used"] == expected_used
        {
            break;
        }
    }
    let mut looks = (&mut new.looks).await.unwrap();
    looks.wait_for(|&n| n >= 1).await.unwrap();
    looks
}

async fn task_build(p: &Player, built: &Value, id: &str, issue: u64) -> Value {
    let mut other = built.clone();
    other["env"]["id"] = format!("built-{id}").into();
    other["env"]["about"]["issue"] = issue.into();
    other["body"]["id"] = id.into();
    other["body"]["head"] = format!("{issue:040x}").into();
    p.connect("builder")
        .doc_create(&format!("doc.builder.build.{id}"), build_doc(p, &other))
        .await
        .unwrap();
    other
}

fn gated_program_with_line(gate: &Gate, line: &str) -> Vec<u8> {
    let text = String::from_utf8(gate.program.clone()).unwrap();
    text.replace("echo >&5\n", &format!("echo '{line}'\necho >&5\n"))
        .into_bytes()
}

async fn pack_two_steps(p: &Player, step2_bytes: Vec<u8>) -> (Value, BTreeMap<String, Vec<u8>>) {
    let own = BTreeMap::from([
        ("artifacts/pack/tests.toml".into(), TWO_STEPS.into()),
        ("artifacts/pack/tests/second".into(), step2_bytes),
    ]);
    let (mut built, files) = pack_files(p, own).await;
    built["body"]["steps"][0]["artifacts"]
        .as_array_mut()
        .unwrap()
        .push("artifacts/pack/tests/second".into());
    let id = built["body"]["id"].as_str().unwrap();
    let builder_hub = p.connect("builder");
    let key = format!("doc.builder.build.{id}");
    let rev = builder_hub.doc_get(&key).await.unwrap().unwrap().revision;
    builder_hub
        .doc_update(&key, build_doc(p, &built), rev)
        .await
        .unwrap();
    (built, files)
}

async fn start_gated_run(
    p: &mut Player,
    h: &Arc<dyn Hub>,
    built: &Value,
    gate: &mut Gate,
) -> hgl_ai_kit::Revisions {
    let mut run = h
        .doc_watch(&format!("doc.tester.run.{GATE_RUN}"))
        .await
        .unwrap();
    p.give_raw("evt.builder.built.v1", built).unwrap();
    until(&mut run, runs_unit).await;
    gate.reached(until(&mut run, |r| r["published"] == true))
        .await;
    run
}

async fn create_dead_run(p: &Player, h: &Arc<dyn Hub>, id: &str, issue: u64) -> Value {
    let mut dead_run = fixture(p, "doc.tester.run.v2", "ready-worker.json");
    dead_run["id"] = id.into();
    dead_run["host"] = "test-a".into();
    dead_run["status"] = "running".into();
    dead_run["taking"] = true.into();
    dead_run["sent_start"] = true.into();
    dead_run["published"] = false.into();
    dead_run["about"] = json!({"repo": "demo", "issue": issue});
    h.doc_create(&format!("doc.tester.run.{id}"), dead_run.clone())
        .await
        .unwrap();
    dead_run
}

fn create_cap_record(records: &Records, evidence: &[u8]) -> RecordHeld {
    let nonce = crate::exec::launch::new_nonce().unwrap();
    let held = records
        .create(Record {
            nonce,
            what: "step".into(),
            owner: std::process::id(),
            container: Container::Cap { pid: 1, leader: 1 },
            roots: vec![],
            boot: hgl_ai_kit::way::boot_id(),
        })
        .unwrap();
    std::fs::write(held.evidence(), evidence).unwrap();
    held
}

async fn trigger_end(p: &mut Player, kind: &str, build: &str, about: &Value) {
    match kind {
        "cancel" => {
            let reason = format!("ended: replaced by {}", "a".repeat(40));
            let lander = p.connect("lander");
            lander
                .doc_create(
                    &format!("doc.lander.cancel.{build}"),
                    json!({"id": build, "reason": reason}),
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
            let mut close = fixture(p, "evt.coordinator.decision.v2", "assign.json");
            close["env"]["about"] = about.clone();
            close["body"]["action"] = "closed".into();
            p.give_raw("evt.coordinator.decision.v2", &close).unwrap();
        }
        _ => unreachable!(),
    }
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
        let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), ONE_STEP.into())]);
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
        let _run1 = start_gated_run(&mut p, &h, &built1, &mut gate1).await;

        let mut new = spawn_standby(&h, dir.path(), res, vec![gate1.pipes()], None).await;
        let _looks = roll_to(&h, &old, &mut new, 1).await;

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
        let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), ONE_STEP.into())]);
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
        let _run1 = start_gated_run(&mut p, &h, &built1, &mut gate1).await;

        let mut new = spawn_standby(&h, dir.path(), res, vec![gate1.pipes()], None).await;
        let _looks = roll_to(&h, &old, &mut new, 1).await;

        let mut row = h.doc_watch(ROW).await.unwrap();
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
            let mut gate2 = Gate::new();
            let mark_dir = tempfile::tempdir().unwrap();
            let step2_mark = mark_dir.path().join("step2-ran");
            let step2_bytes = if race_pass {
                gate2.program.clone()
            } else {
                format!(
                    "#!/bin/sh\necho ran >'{}'\necho 'test second ... ok'\n",
                    step2_mark.display()
                )
                .into_bytes()
            };
            let (built1, mut files) = pack_two_steps(&p, step2_bytes).await;
            let b1 = built1["body"]["id"].as_str().unwrap().to_owned();
            files.insert(format!("{b1}:{CHECK}"), gate1.program.clone());
            let server = builder(&p, files).await;
            let h = p.connect("tester");
            let res = json!({"slots": 2, "concurrency": 1, "step_reserve_gib": 0});
            let pipes = vec![gate1.pipes(), gate2.pipes(), mark_dir.path().to_path_buf()];
            let old = spawn_slot(h.clone(), dir.path(), res.clone(), pipes.clone(), None);
            let run1_key = format!("doc.tester.run.{GATE_RUN}");
            let mut run1 = start_gated_run(&mut p, &h, &built1, &mut gate1).await;

            let mut new = spawn_standby(&h, dir.path(), res, pipes, None).await;
            let _looks = roll_to(&h, &old, &mut new, 1).await;

            if race_pass {
                // Hold step2 at gate2, then race the end against the final pass commit.
                gate1.open();
                gate2
                    .reached(until(&mut run1, |r| r["published"] == true))
                    .await;
                let pass_put = p.hub.gate(&format!("put:{run1_key}"));
                gate2.open();
                pass_put.reached().await;
                trigger_end(&mut p, kind, &b1, &built1["env"]["about"]).await;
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
                trigger_end(&mut p, kind, &b1, &built1["env"]["about"]).await;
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
    let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), ONE_STEP.into())]);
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
    let _run1 = start_gated_run(&mut p, &h, &built1, &mut gate1).await;

    // Roll to Tester 2; Tester 2 starts Build 2 and holds it at gate2.
    let mut t2 = spawn_standby(&h, dir.path(), res.clone(), pipes.clone(), None).await;
    let _looks2 = roll_to(&h, &t1, &mut t2, 1).await;

    let mut row = h.doc_watch(ROW).await.unwrap();
    p.give_raw("evt.builder.built.v1", &built2).unwrap();
    until(&mut row, |r| r["used"] == 2).await;
    let run2_key = run_of(h.as_ref(), &json!(b2)).await;
    let mut run2 = h.doc_watch(&run2_key).await.unwrap();
    gate2
        .reached(until(&mut run2, |r| r["published"] == true))
        .await;

    // Roll again to Tester 3 while Tester 1 and Tester 2 each hold one of the two places.
    let mut t3 = spawn_standby(&h, dir.path(), res, pipes, None).await;
    let _looks3 = roll_to(&h, &t2, &mut t3, 2).await;

    // Build 3 arrives at Tester 3 and must wait until either run releases its place.
    let mut row = h.doc_watch(ROW).await.unwrap();
    p.give_raw("evt.builder.built.v1", &built3).unwrap();
    until(&mut row, |r| r["waiting"] == 1).await;
    let run3_key = run_of(h.as_ref(), &json!(b3)).await;
    assert_eq!(
        h.doc_get(&run3_key).await.unwrap().unwrap().value["status"],
        "queued"
    );
    assert!(events(&p, "evt.tester.verdict").is_empty());

    // Release Tester 1's run: Tester 3 immediately starts and finishes Build 3 while Tester 2 runs.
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
        let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), ONE_STEP.into())]);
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
        let mut run1 = start_gated_run(&mut p, &h, &built1, &mut gate1).await;

        let mut new = spawn_standby(&h, dir.path(), res, pipes, None).await;
        let mut new_looks = roll_to(&h, &old, &mut new, 1).await;

        // Keep new tester alive with Build 2 while Build 1 rejects its cap result.
        let mut row = h.doc_watch(ROW).await.unwrap();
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
        let records = Records::new(dir.path().join("records"));
        let before_look = *new_looks.borrow_and_update();
        p.clock.advance(chrono::Duration::seconds(1));
        new_looks.wait_for(|&n| n > before_look).await.unwrap();
        assert!(
            records.dead().unwrap().is_empty(),
            "recovery must have cleared the cap record from the saved result"
        );
        p.clock.advance(chrono::Duration::seconds(2));
        pub_gate.reached().await;
        assert!(
            observer.others().unwrap().runs.contains_key(GATE_RUN),
            "Live must still be held when recovery unblocks publication"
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
        let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), ONE_STEP.into())]);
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
        let mut run1 = start_gated_run(&mut p, &h, &built1, &mut gate1).await;

        let mut new = spawn_standby(&h, dir.path(), res.clone(), pipes.clone(), None).await;
        let mut new_looks = roll_to(&h, &old, &mut new, 1).await;

        // Start a third standby so two testers answer req.tester.health concurrently.
        let standby = spawn_standby(&h, dir.path(), res, pipes, None).await;

        gate1.open();
        until(&mut run1, |r| r["status"] == "not-run").await;
        let before_look = *new_looks.borrow_and_update();
        p.clock.advance(chrono::Duration::seconds(1));
        new_looks.wait_for(|&n| n > before_look).await.unwrap();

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
        let mut row = h.doc_watch(ROW).await.unwrap();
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

async fn query_health(p: &Player, h: &Arc<dyn Hub>) -> Value {
    let operator = p.connect("operator");
    let until_at = h.clock().now() + chrono::Duration::minutes(1);
    let ask = hgl_ai_kit::Draft::new("req.tester.health", json!({}));
    let hgl_ai_kit::Answer::Reply(reply) = operator.request(ask, until_at).await.unwrap() else {
        panic!("expected health reply");
    };
    reply.body["value"].clone()
}

fn has_restart_check(value: &Value) -> bool {
    value["checks"].as_array().is_some_and(|checks| {
        checks.iter().any(|c| {
            c["name"] == "cap recovery" && c["fix"].as_str().is_some_and(|f| f.contains("restart"))
        })
    })
}

/// Proposal test 4: kill each tester in turn. Neither can launch past an unproven exit.
/// After recovery the surviving run finishes once and the dead one's place returns.
#[tokio::test]
async fn handover_kill_each_tester_in_turn() {
    let e = Examples::new();
    const PROVABLE_CAP: &[u8] = b"{\"cap\":\"result\",\"status\":143,\"command_status\":143,\
        \"memory_limit\":false,\"time_limit\":false,\"stopped\":true}\n";

    // Direction 1 (unproven + provable): kill the old tester while the new tester survives.
    for unproven in [true, false] {
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut gate_new = Gate::new();
        let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), ONE_STEP.into())]);
        let (built_dead, mut files) = pack_files(&p, own).await;
        let b_surv = "20261219-090530-ab12cd";
        let b_next = "20261219-090531-ab12cd";
        let built_surv = task_build(&p, &built_dead, b_surv, 2).await;
        let built_next = task_build(&p, &built_dead, b_next, 3).await;
        files.insert(format!("{b_surv}:{CHECK}"), gate_new.program.clone());
        let server = builder(&p, files).await;
        let h = p.connect("tester");
        let res = json!({"slots": 2, "concurrency": 1, "step_reserve_gib": 0});

        // Old tester holds GATE_RUN (Live + a cap record, unproven or provable).
        let old_cfg: crate::lane::Settings =
            serde_json::from_value(json!({"host":"test-a","root":dir.path(),"resources":res}))
                .unwrap();
        let old_lane = Lane::new(old_cfg).unwrap();
        let dead_run = create_dead_run(&p, &h, GATE_RUN, 1).await;
        old_lane.take(&dead_run).unwrap();
        let _old_live = old_lane.live.register(GATE_RUN, 1).unwrap();
        let evidence = if unproven { b"" as &[u8] } else { PROVABLE_CAP };
        let old_rec = create_cap_record(old_lane.launcher.records().unwrap(), evidence);

        // New tester takes over beside old_live and runs b_surv in the second place.
        let mut row = h.doc_watch(ROW).await.unwrap();
        let mut new = spawn_slot(h.clone(), dir.path(), res, vec![gate_new.pipes()], None);
        until(&mut row, |r| r["used"] == 1).await;
        let mut new_looks = (&mut new.looks).await.unwrap();
        new_looks.wait_for(|&n| n >= 1).await.unwrap();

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
        let next_key = run_of(h.as_ref(), &json!(b_next)).await;

        // Kill old tester (drop its record lock and Live lock).
        let before_look = *new_looks.borrow_and_update();
        drop(old_rec);
        drop(_old_live);

        if unproven {
            // Surviving live `new` hits the unproven exit: reports restart in health,
            // retains the dead run's claim, and cannot launch `b_next`.
            new_looks.wait_for(|&n| n > before_look).await.unwrap();
            let health = query_health(&p, &h).await;
            assert!(
                has_restart_check(&health),
                "surviving new tester must report restart: {health}"
            );
            let dead_now = h
                .doc_get(&format!("doc.tester.run.{GATE_RUN}"))
                .await
                .unwrap()
                .unwrap()
                .value;
            assert_eq!(dead_now["status"], "running", "{dead_now}");
            assert_ne!(dead_now["published"], true, "{dead_now}");
            assert_eq!(
                h.doc_get(&next_key).await.unwrap().unwrap().value["status"],
                "queued"
            );
            assert!(events(&p, "evt.tester.verdict").is_empty());
            gate_new.open();
            new.stop();
            new.end().await;
            server.abort();
            continue;
        }

        // Provable kill: new tester recovers the dead run and returns its place to b_next.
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

    // Direction 2 (unproven + provable): kill the new tester while the old tester survives.
    for unproven in [true, false] {
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut gate_old = Gate::new();
        let mark_dir = tempfile::tempdir().unwrap();
        let step2_mark = mark_dir.path().join("step2-ran");
        let step2_script = format!(
            "#!/bin/sh\necho ran >'{}'\necho 'test second ... ok'\n",
            step2_mark.display()
        );
        let (built_old, mut files) = pack_two_steps(&p, step2_script.into_bytes()).await;
        let b_old = built_old["body"]["id"].as_str().unwrap().to_owned();
        let b_next = "20261219-090532-ab12cd";
        let built_next = task_build(&p, &built_old, b_next, 3).await;
        files.insert(format!("{b_old}:{CHECK}"), gate_old.program.clone());
        let server = builder(&p, files).await;
        let h = p.connect("tester");
        let res = json!({"slots": 2, "concurrency": 1, "step_reserve_gib": 0});
        let pipes = vec![gate_old.pipes(), mark_dir.path().to_path_buf()];

        // Old tester holds b_old step 1 at gate_old, hands over to a second tester that dies.
        let old = spawn_slot(h.clone(), dir.path(), res.clone(), pipes.clone(), None);
        let mut run_old = start_gated_run(&mut p, &h, &built_old, &mut gate_old).await;

        let mut killed = spawn_standby(&h, dir.path(), res.clone(), pipes.clone(), None).await;
        let _looks = roll_to(&h, &old, &mut killed, 1).await;
        killed.stop();
        killed.end().await;

        let dead_id = "20261219-101509-dead01";
        let _dead_run = create_dead_run(&p, &h, dead_id, 2).await;
        let records = Records::new(dir.path().join("records"));
        let evidence = if unproven { b"" as &[u8] } else { PROVABLE_CAP };
        let bad_rec = create_cap_record(&records, evidence);
        drop(bad_rec);

        if unproven {
            // Surviving live `old` finishes step 1 and attempts to launch step 2 against the
            // unproven exit: step 2 must not launch, no verdict is sent, claim stays retained.
            gate_old.open();
            let stopped = until(&mut run_old, |r| r["status"] == "not-run").await;
            assert!(
                !step2_mark.exists(),
                "old tester launched step 2 past unproven exit"
            );
            assert_ne!(stopped["published"], true, "{stopped}");
            assert_ne!(stopped["freed"], true, "{stopped}");
            assert!(events(&p, "evt.tester.verdict").is_empty());

            // A replacement tester cannot start past the unproven exit either.
            let cfg: crate::lane::Settings =
                serde_json::from_value(json!({"host":"test-a","root":dir.path(),"resources":res}))
                    .unwrap();
            let err = Worker::new(Lane::new(cfg).unwrap())
                .start(h.clone())
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(RECOVERY), "{err}");

            // Second signal ends the draining old tester so the test cleans up.
            old.stop();
            old.end().await;
            server.abort();
            continue;
        }

        // Provable kill: replacement recovers dead_id, returns its place to b_next, and the
        // surviving old tester finishes step 1 + step 2 and publishes its pass verdict once.
        let replacement = spawn_slot(h.clone(), dir.path(), res, pipes, None);
        let mut dead_watch = h
            .doc_watch(&format!("doc.tester.run.{dead_id}"))
            .await
            .unwrap();
        let dead_ended = until(&mut dead_watch, |r| r["published"] == true).await;
        assert_eq!(dead_ended["status"], "not-run");
        assert_eq!(dead_ended["reason"], "tester restarted");

        p.give_raw("evt.builder.built.v1", &built_next).unwrap();
        p.hub
            .until(|_| events(&p, "evt.tester.verdict").len() == 1)
            .await;
        assert_eq!(events(&p, "evt.tester.verdict")[0].body["build"], b_next);

        gate_old.open();
        old.end().await;
        assert!(
            step2_mark.exists(),
            "surviving old tester must run step 2 after recovery"
        );
        p.hub
            .until(|_| events(&p, "evt.tester.verdict").len() == 2)
            .await;
        let verdicts = events(&p, "evt.tester.verdict");
        let old_verdicts: Vec<_> = verdicts
            .iter()
            .filter(|m| m.body["build"] == b_old)
            .collect();
        assert_eq!(old_verdicts.len(), 1);
        assert_eq!(old_verdicts[0].body["status"], "pass");
        replacement.stop();
        replacement.end().await;
        server.abort();
    }
}
