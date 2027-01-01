//! A run's record alone tells what it waits for and which step it is on.
use super::*;
use hgl_ai_kit::Revisions;
use tokio::{io::AsyncReadExt, net::unix::pipe};

pub(super) const CHECK: &str = "artifacts/pack/tests/check";
pub(super) const GATE_RUN: &str = "20261219-101502-3cb902";

/// Packed tests that each wait for one line of the test.
pub(super) struct Gate {
    line: std::fs::File,
    up: pipe::Receiver,
    // Without it `up` has its end before a program opens it.
    _up_here: std::fs::File,
    pub(super) program: Vec<u8>,
    dir: tempfile::TempDir,
}

impl Gate {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let pipe = |name: &str| {
            let pipe = dir.path().join(name);
            let path = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
            // SAFETY: a valid path that ends in NUL.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            pipe
        };
        let (gate, at) = (pipe("gate"), pipe("up"));
        // Open at both ends, so that neither side waits for the other to open.
        let mut both = std::fs::OpenOptions::new();
        let line = both.read(true).write(true).open(&gate).unwrap();
        let up = pipe::OpenOptions::new().open_receiver(&at).unwrap();
        let up_here = std::fs::OpenOptions::new().write(true).open(&at).unwrap();
        // The program too opens both ends first: no open waits, also when a test that
        // failed has closed its own. Then it keeps the reading end alone, so that its
        // read ends once the test is gone.
        let program = format!(
            "#!/bin/sh\nexec 3<>'{gate}' 4<'{gate}' 3>&- 5<>'{}'\necho >&5\nread line <&4\necho 'test unit ... ok'\n",
            at.display(),
            gate = gate.display()
        );
        Self {
            line,
            up,
            _up_here: up_here,
            program: program.into_bytes(),
            dir,
        }
    }
    /// One of the tests has the gate open to read. It fails if `ended` comes first: the
    /// end of the run, whose program then never had it open.
    pub(super) async fn reached(&mut self, ended: impl Future<Output = impl std::fmt::Debug>) {
        let mut byte = [0];
        tokio::select! {
            biased;
            read = self.up.read_exact(&mut byte) => { read.unwrap(); }
            end = ended => panic!("the run ended before its program was at the gate: {end:?}"),
        }
    }
    /// The directory that a program has to be granted.
    pub(super) fn pipes(&self) -> std::path::PathBuf {
        self.dir.path().into()
    }
    pub(super) fn open(&mut self) {
        std::io::Write::write_all(&mut self.line, b"go\n").unwrap();
    }
}

/// `start`, where the programs may open the pipes of `gates`, also under the real cap.
pub(super) async fn start_gated(
    p: &Player,
    e: &Examples,
    dir: &Path,
    gates: &[&Gate],
) -> (Worker, Running) {
    let mut lane = lane(dir);
    let pipes = gates.iter().map(|gate| gate.pipes());
    lane.launcher.marks.extend(pipes);
    let (w, h) = (Worker::new(lane), p.connect("tester"));
    w.start(h.clone()).await.unwrap();
    let service = serve(h, e, &w).await;
    (w, service)
}

/// The record as it is once `is` holds. It fails if the run is over without that.
pub(super) async fn until(record: &mut Revisions, is: impl Fn(&Value) -> bool) -> Value {
    loop {
        let doc = record.next().await.unwrap().unwrap();
        if is(&doc.value) {
            return doc.value;
        }
        // Nothing follows the end that was told.
        assert!(doc.value["published"] != true, "it ended: {}", doc.value);
    }
}

pub(super) fn runs_unit(r: &Value) -> bool {
    r["status"] == "running" && r["steps"][0]["status"] == "running"
}

pub(super) fn waits(r: &Value, at: Option<u64>, why: &str) -> bool {
    r["status"] == "queued" && r["queue_position"].as_u64() == at && r["reason"] == why
}

/// The run that tests `build`, which has one.
pub(super) async fn run_of(h: &dyn Hub, build: &Value) -> String {
    let runs = crate::service::records(h).await.unwrap();
    let run = runs.iter().find(|r| r["build"] == *build).unwrap();
    format!("doc.tester.run.{}", run["id"].as_str().unwrap())
}

/// A further build of `built`, with the builder's record of it.
pub(super) async fn another(
    p: &Player,
    built: &Value,
    id: &str,
    change: impl Fn(&mut Value),
) -> Value {
    let mut other = built.clone();
    other["env"]["id"] = format!("built-{id}").into();
    other["body"]["id"] = id.into();
    change(&mut other["body"]);
    p.connect("builder")
        .doc_create(&format!("doc.builder.build.{id}"), build_doc(p, &other))
        .await
        .unwrap();
    other
}

/// Replay the contention in #5974 with two places and thirteen units.
/// Under the former task lock none of the twelve followers could finish
/// before the first was released. The second place can now run all twelve.
#[tokio::test]
async fn twelve_other_units_finish_while_the_first_of_one_task_is_held() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut gate = Gate::new();
    let own = BTreeMap::from([
        (
            "20261219-090500-ab12cd:artifacts/pack/tests/check".into(),
            gate.program.clone(),
        ),
        (
            "artifacts/pack/tests.toml".into(),
            b"repo='demo'\n[[step]]\nname='unit'\nrun='tests/check'\nparser='cargo'\n".to_vec(),
        ),
    ]);
    let (built, server) = pack_with(&p, own).await;
    let h = p.connect("tester");
    let mut lane = lane(dir.path());
    lane.cfg.resources.slots = Some(2);
    lane.launcher.marks.push(gate.pipes());
    let w = Worker::new(lane);
    w.start(h.clone()).await.unwrap();
    let mut service = serve(h.clone(), &e, &w).await;
    deliver_build(&mut p, &mut service, &built).await;
    gate.reached(w.drained()).await;

    let mut others = Vec::new();
    for n in 1..=12 {
        let id = format!("20261219-0905{n:02}-ab12cd");
        let other = another(&p, &built, &id, |b| {
            b["unit"] = format!("unit-{n}").into();
        })
        .await;
        deliver_build(&mut p, &mut service, &other).await;
        let name = run_of(h.as_ref(), &other["body"]["id"]).await;
        others.push(h.doc_watch(&name).await.unwrap());
    }
    for mut record in others {
        let done = until(&mut record, |r| {
            let why = r["reason"].as_str().unwrap_or_default();
            assert!(!why.contains("same task"), "{why}");
            r["published"] == true
        })
        .await;
        assert_eq!(done["status"], "pass", "{done}");
        assert_eq!(done["about"]["issue"], 12);
    }
    assert_eq!(events(&p, "evt.tester.verdict").len(), 12);
    gate.open();
    w.drained().await;
    assert_eq!(events(&p, "evt.tester.verdict").len(), 13);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn a_run_is_followed_from_queued_to_its_end_by_its_record() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let mut gate = Gate::new();
    let own = BTreeMap::from([(CHECK.to_owned(), gate.program.clone())]);
    let (built, server) = pack_with(&p, own).await;
    let h = p.connect("tester");
    let (w, mut service) = start_gated(&p, &e, dir.path(), &[&gate]).await;
    deliver_build(&mut p, &mut service, &built).await;
    let first = format!("doc.tester.run.{GATE_RUN}");
    let mut first = h.doc_watch(&first).await.unwrap();
    until(&mut first, runs_unit).await;

    // Named tests of the same task, one of which the trigger leaves out.
    let mut request = requests::custom(&p, &built);
    request["body"]["steps"] = json!(["unit", "night"]);
    request["body"]["worktree_trigger"] = "full".into();
    request["body"].as_object_mut().unwrap().remove("times");
    let reply = ask(&mut p, &mut service, "req.tester.run.v1", &request).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    let id = request["body"]["id"].as_str().unwrap();
    let mut record = h.doc_watch(&format!("doc.tester.run.{id}")).await.unwrap();
    let place = "waits for a free place: test-a has 1 test run at a time";
    let queued = until(&mut record, |r| waits(r, Some(1), place)).await;
    assert_eq!(queued["steps"], json!([]));

    // An artifact joins behind the named tests, even though it has no task.
    let artifact = another(&p, &built, "20261219-090503-ab12cd", |b| {
        b["purpose"] = "artifact".into();
        b["base_sha"] = b["head"].clone();
        b["version"] = b["head"].clone();
    });
    let artifact = artifact.await;
    deliver_build(&mut p, &mut service, &artifact).await;
    let second = run_of(h.as_ref(), &artifact["body"]["id"]).await;
    let mut second = h.doc_watch(&second).await.unwrap();
    until(&mut second, |r| waits(r, Some(2), place)).await;
    // Neither has started, and no event says so.
    assert_eq!(events(&p, "evt.tester.run").len(), 1);

    gate.open();
    let first = until(&mut first, |r| r["status"] == "pass").await;
    // The first of its kind had nothing to go by. The next has the first.
    assert!(first["usual_ms"].is_null());
    let usual = &first["wall_ms"];
    until(&mut second, |r| waits(r, Some(1), place)).await;
    let running = until(&mut record, runs_unit).await;
    assert!(running["queue_position"].is_null() && running["reason"].is_null());
    assert_eq!(running["total_steps"], 2);
    let night = &running["steps"][1];
    assert_eq!(night["name"], "night");
    assert_eq!(night["status"], "skipped");
    assert_eq!(night["trigger_skip"], "trigger-mismatch");
    gate.open();
    let ended = until(&mut record, |r| r["status"] == "pass").await;
    assert_eq!(ended["steps"][0]["status"], "pass");
    assert_eq!(ended["steps"][1], *night);
    assert!(ended["queue_position"].is_null() && ended["reason"].is_null());
    // The first run did not run just these tests.
    assert!(ended["usual_ms"].is_null());

    let next = until(&mut second, |r| runs_unit(r) && r["usual_ms"] == *usual).await;
    gate.open();
    until(&mut second, |r| r["status"] == "pass").await;
    let mut contracts = Contracts::open(&e.roots()).unwrap();
    for r in [&queued, &running, &next] {
        let errors = contracts.check("doc.tester.run.v2", r);
        assert!(errors.is_empty(), "{errors:?}");
    }

    w.drained().await;
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn a_run_names_the_one_whose_result_it_waits_for_and_an_end_leaves_no_step_running() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    // One each: no line for the second run can go to the one that is ended.
    let (never, mut gate) = (Gate::new(), Gate::new());
    let same = "20261219-090501-ab12cd";
    let own = BTreeMap::from([
        (CHECK.to_owned(), never.program.clone()),
        (format!("{same}:{CHECK}"), gate.program.clone()),
    ]);
    let (built, server) = pack_with(&p, own).await;
    let h = p.connect("tester");
    let (w, mut service) = start_gated(&p, &e, dir.path(), &[&never, &gate]).await;
    deliver_build(&mut p, &mut service, &built).await;
    let first = format!("doc.tester.run.{GATE_RUN}");
    let mut first = h.doc_watch(&first).await.unwrap();
    until(&mut first, runs_unit).await;
    let of = built["body"]["id"].clone();
    let same = another(&p, &built, same, |b| {
        b["reused"] = json!({"from":of,"host":"host-a","how":"pass"});
    });
    let same = same.await;
    deliver_build(&mut p, &mut service, &same).await;
    let second = run_of(h.as_ref(), &same["body"]["id"]).await;
    let mut second = h.doc_watch(&second).await.unwrap();
    let why = format!("waits for test run {GATE_RUN} of the same build");
    until(&mut second, |r| waits(r, None, &why)).await;

    let mut end = fixture(&p, "override.tester.v2", "end.json");
    end["body"]["item"]["id"] = GATE_RUN.into();
    let reply = ask(&mut p, &mut service, "override.tester.v2", &end).await;
    assert_eq!(reply, Reply::done());
    let ended = until(&mut first, |r| r["status"] == "not-run").await;
    assert_eq!(ended["reason"], "ended");
    assert_eq!(ended["steps"][0]["name"], "unit");
    assert_eq!(ended["steps"][0]["status"], "stopped");

    // Without a result to take over, it does the work itself.
    until(&mut second, runs_unit).await;
    gate.open();
    let passed = until(&mut second, |r| r["status"] == "pass").await;
    assert!(passed["reason"].is_null() && passed["reused"].is_null());
    w.drained().await;
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}
