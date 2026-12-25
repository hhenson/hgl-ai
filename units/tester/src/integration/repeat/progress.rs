//! Progress that cannot be published leaves the run's outcome alone.
use super::*;
use tokio::{io::AsyncReadExt, net::unix::pipe};

const PROGRESS: &str = "evt.tester.progress";
const CHECK: &str = "artifacts/pack/tests/check";

fn ids(p: &Player) -> Vec<String> {
    events(p, PROGRESS).into_iter().map(|m| m.env.id).collect()
}

fn suites_left(p: &Player) -> Vec<u64> {
    let left = |m: &Message| {
        let fields = m.body["fields"].as_array().unwrap();
        let left = fields.iter().find(|f| f["name"] == "suites_left").unwrap();
        left["value"].as_u64().unwrap()
    };
    events(p, PROGRESS).iter().map(left).collect()
}

/// The ids that a run's progress has, in order and without a gap.
fn numbered(ids: &[String]) -> bool {
    let run = ids[0].strip_suffix("p0").unwrap();
    ids.iter()
        .enumerate()
        .all(|(n, id)| *id == format!("{run}p{n}"))
}

#[tokio::test]
async fn an_unpublished_progress_event_does_not_end_a_passing_run() {
    let e = Examples::new();
    // The program ends only when the test lets it, after the failure is seen.
    let gates = tempfile::tempdir().unwrap();
    let gate = gates.path().join("gate");
    let path = std::ffi::CString::new(gate.to_str().unwrap()).unwrap();
    // SAFETY: a valid path that ends in NUL.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    // It opens both ends first, so its open does not wait, also when a test that failed
    // has closed its own. It keeps the reading end alone: its read ends with the test.
    let program = format!(
        "#!/bin/sh\nexec 3<>'{gate}' 4<'{gate}' 3>&-\nread line <&4\necho 'test unit ... ok'\n",
        gate = gate.display()
    );
    let mut undisturbed = 0;
    // None, one that its retry replaces, and every one.
    for failures in [0, 1, 50] {
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let own = BTreeMap::from([(CHECK.to_owned(), program.clone().into_bytes())]);
        let (built, server) = pack_with(&p, own).await;
        for _ in 0..failures {
            p.hub.cut(PROGRESS, 0);
        }
        let hub = cut::Cut::new(p.connect("tester"));
        let mut lane = lane(dir.path());
        // The step may open the gate, also under the real cap.
        lane.launcher.marks.push(gates.path().into());
        let w = Worker::new(lane);
        w.start(hub.clone()).await.unwrap();
        let mut service = serve(hub.clone(), &e, &w).await;
        // Open at both ends, so the line waits for the program and this test
        // waits for neither, also when the program never starts.
        let mut both = std::fs::OpenOptions::new();
        let mut line = both.read(true).write(true).open(&gate).unwrap();
        deliver_build(&mut p, &mut service, &built).await;
        if failures > 0 {
            tokio::select! {
                biased;
                _ = hub.publish_failed.notified() => {}
                _ = w.drained() => panic!("{:?}", events(&p, "evt.tester.not_run")),
            }
        }
        std::io::Write::write_all(&mut line, b"go\n").unwrap();
        w.drained().await;
        drop(line);
        let verdicts = events(&p, "evt.tester.verdict");
        assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
        assert_eq!(verdicts[0].body["status"], "pass");
        assert!(verdicts[0].body["not_run_cause"].is_null());
        let sent = ids(&p);
        match failures {
            0 => undisturbed = sent.len(),
            1 => assert_eq!(sent.len(), undisturbed),
            _ => assert!(sent.is_empty()),
        }
        assert!(sent.is_empty() || numbered(&sent), "{sent:?}");
        server.abort();
    }
    assert!(undisturbed > 1);
}

#[tokio::test]
async fn an_end_still_stops_a_run_whose_progress_is_not_published() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pipes = tempfile::tempdir().unwrap();
    let pipe = |name: &str| {
        let at = pipes.path().join(name);
        let path = std::ffi::CString::new(at.to_str().unwrap()).unwrap();
        // SAFETY: a valid path that ends in NUL.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        // Open at both ends, so that neither side waits for the other to open.
        let end = pipe::OpenOptions::new().open_receiver(&at).unwrap();
        let other = std::fs::OpenOptions::new().write(true).open(&at).unwrap();
        (end, other, at)
    };
    // The program has `held` open for as long as it runs. No line comes on `never`,
    // and a test that fails closes it, which ends a program that is left. The program
    // has both ends of each open for a moment, so that no open waits for the test.
    let (mut held, held_here, held_at) = pipe("held");
    let (_never, _never_here, never_at) = pipe("never");
    let wait = format!(
        "#!/bin/sh\nexec 5<>'{held}' 3>'{held}' 5>&- 6<>'{never}' 4<'{never}' 6>&-\necho >&3\nread line <&4\n",
        held = held_at.display(),
        never = never_at.display()
    );
    let own = BTreeMap::from([(CHECK.to_owned(), wait.into_bytes())]);
    let (built, server) = pack_with(&p, own).await;
    for _ in 0..50 {
        p.hub.cut(PROGRESS, 0);
    }
    let hub = cut::Cut::new(p.connect("tester"));
    let mut lane = lane(dir.path());
    // The step may open the pipes, also under the real cap.
    lane.launcher.marks.push(pipes.path().into());
    let w = Worker::new(lane);
    w.start(hub.clone()).await.unwrap();
    let mut service = serve(hub.clone(), &e, &w).await;
    deliver_build(&mut p, &mut service, &built).await;
    let started = async {
        hub.publish_failed.notified().await;
        held.read_exact(&mut [0]).await.unwrap();
    };
    tokio::select! {
        biased;
        _ = started => {}
        _ = w.drained() => panic!("{:?}", events(&p, "evt.tester.not_run")),
    }
    // From here on only the step has it open to write.
    drop(held_here);
    let id = "20261219-101502-3cb902";
    let mut end = fixture(&p, "override.tester.v2", "end.json");
    end["body"]["item"]["id"] = id.into();
    let reply = ask(&mut p, &mut service, "override.tester.v2", &end).await;
    assert_eq!(reply, Reply::done());
    w.drained().await;
    let ended = events(&p, "evt.tester.not_run");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].body["reason"], "ended");
    assert_eq!(ended[0].body["not_run_cause"], "ended");
    assert!(events(&p, "evt.tester.verdict").is_empty());
    // hgl-ai#3739: the pipe has its end once no process of the step is left.
    let mut rest = Vec::new();
    let left = held.read_to_end(&mut rest);
    // test-sleeps: exception: guards a hang if a process is left, the event is the pipe's end
    let ended = tokio::time::timeout(std::time::Duration::from_secs(180), left).await;
    ended.expect("a process of the step is left").unwrap();
    server.abort();
}

#[tokio::test]
async fn a_step_that_the_trigger_leaves_out_is_no_suite_that_remains() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let mut request = requests::custom(&p, &built);
    request["body"]["steps"] = json!(["unit", "night"]);
    request["body"]["worktree_trigger"] = "full".into();
    request["body"].as_object_mut().unwrap().remove("times");
    let reply = ask(&mut p, &mut service, "req.tester.run.v1", &request).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    w.drained().await;
    let note = &events(&p, "note.test")[0].body;
    assert_eq!(note["steps"][1]["name"], "night");
    assert_eq!(note["steps"][1]["status"], "skipped");
    let left = suites_left(&p);
    assert_eq!(left.first(), Some(&1), "{left:?}");
    assert_eq!(left.last(), Some(&0), "{left:?}");
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

/// hgl-ai#3570: `last` never starts, once for a step that the trigger leaves out and
/// once for one whose program could not start.
#[tokio::test]
async fn a_suite_that_ends_without_a_start_does_not_remain() {
    for (needed, sdk_present) in [("night", true), ("unit", false)] {
        let e = Examples::new();
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let recipe = format!(
            "repo='demo'
unit='builder'
[[step]]
name='unit'
run='tests/check'
parser='cargo'
needs=['sdk:demo-kit']
[[step]]
name='night'
on=['nightly']
run='tests/check'
parser='cargo'
[[step]]
name='last'
run='tests/check'
parser='cargo'
needs=['step:{needed}']
"
        );
        let own = BTreeMap::from([("artifacts/pack/tests.toml".into(), recipe.into_bytes())]);
        let (built, server) = pack_with(&p, own).await;
        let sdks = tempfile::tempdir().unwrap();
        let sdk = sdks.path().join("demo-kit");
        if sdk_present {
            std::fs::create_dir(&sdk).unwrap();
        }
        let mut lane = lane(dir.path());
        let sdk = sdk.display().to_string();
        lane.cfg.sdk.insert("demo-kit".into(), sdk);
        let w = Worker::new(lane);
        let h = p.connect("tester");
        w.start(h.clone()).await.unwrap();
        let mut service = serve(h, &e, &w).await;
        let mut request = requests::custom(&p, &built);
        request["body"]["steps"] = json!(["unit", "night", "last"]);
        request["body"]["worktree_trigger"] = "full".into();
        request["body"].as_object_mut().unwrap().remove("times");
        let reply = ask(&mut p, &mut service, "req.tester.run.v1", &request).await;
        assert_eq!(reply.state, State::Accepted, "{reply:?}");
        w.drained().await;
        assert_eq!(suites_left(&p), [2, 2, 1, 0], "{needed}");
        assert!(numbered(&ids(&p)));
        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
    }
}
